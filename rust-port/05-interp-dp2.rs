//! Slice 05 — A64 data-processing (2-source), plus flag-setting
//! ADDS/SUBS (shifted register).
//!
//! C sources ported (`TranslationLayer/src/interp.c`, layout from
//! `TranslationLayer/src/tl.h`):
//!   * `tl.h:61-62`  — `Cpu` layout (`x[31], sp, pc, N/Z/C/V, v[32][2]`),
//!     reproduced below as a local `#[repr(C)]` type.
//!   * `interp.c:5-18` — `get_reg` / `set_reg` / `mask_sz` / `set_nz` /
//!     `do_add` helpers, ported as `Cpu` methods (same flag semantics).
//!   * `interp.c:294-309` — DP 2-source decode
//!     `(insn & 0x7FE0_0000) == 0x1AC0_0000`, opcode in bits 15-10:
//!     UDIV (2), SDIV (3), LSLV (8), LSRV (9), ASRV (10), RORV (11);
//!     any other matched opcode fell through to `undef` in C.
//!   * `interp.c:221-231` — ADD/SUB shifted-register decode, restricted
//!     here to the flag-setting forms ADDS/SUBS (`S=1`, incl. the
//!     CMP/CMN aliases when `Rd==31`). This includes the `Rm==31`
//!     case: `Rm` is read with `use_sp=false`, i.e. as XZR (0), never
//!     as SP — shifting 0 still yields 0, and `do_add` sets NZCV for
//!     `Rn +/- 0`. `Rn==31` reads SP and `Rd==31` discards the result
//!     (because `S=1`), exactly as in C.
//!   * `interp.c:1154-1156` — the C `undef:` tail maps to
//!     `Dp2Outcome::Undefined` (the integrator should emit the same
//!     diagnostic and return 126); it must not fall through to other
//!     decoders, mirroring `goto undef`.
//!
//! Extensions relative to the C source (which went to `undef`):
//!   * CRC32B/H/W/X (opcodes 16-19), and their CRC32C siblings
//!     CRC32CB/CH/CW/CX (opcodes 20-23) in the same DP2 encoding
//!     space, per the ARM pseudocode. `sz` is opcode bits 1-0 of the
//!     field: size = 8<<sz bits; valid iff `sz==3` exactly when
//!     `sf==1` (CRC32X/CX take a 64-bit `Xm` source, the accumulator
//!     and destination are always `Wn`/`Wd`). Algorithm (equivalent
//!     to ARM `Poly32Mod2` on the bit-reversed operands): XOR the
//!     zero-extended data into the accumulator, then run `size`
//!     LSB-first steps with the reflected polynomial
//!     (IEEE 0xEDB8_8320, Castagnoli 0x82F6_3B78). No initial/final
//!     inversion — that is the caller's job, as with the ACLE
//!     intrinsics.
//!
//! TODO(integrator):
//!   * Wire into the fetch loop: on `Executed` advance
//!     `pc = pc.wrapping_add(4)` (C: `cpu.pc = next; continue;`);
//!     these functions deliberately do not touch `pc`.
//!   * Merge the locally-defined `Cpu`/helpers with the shared
//!     slice-01 types and drop the duplicates; point the
//!     `extern "C"` shims at the C `_Thread_local Cpu cpu` (`tl.h:62`).
//!   * Non-flag-setting ADD/SUB shifted register (`S=0`) belongs to
//!     the shifted-register slice; generalising this file's handler
//!     is just dropping the `S==1` requirement (then `Rd==31` is SP).
//!   * Still `Undefined` here (other slices / later features): DP2
//!     opcodes 0 (SUBP, MTE), 1, 4-7, 12-15, and 24+ (FEAT_CSSC
//!     SMAX/UMAX/SMIN/UMIN, ...). Gate CRC32 on FEAT_CRC32 if the
//!     integrator wants strict feature checks.

// ---------------------------------------------------------------------
// Shared types (local copies; see tl.h:61)
// ---------------------------------------------------------------------

/// Mirror of the C `Cpu` struct (`tl.h:61`). Field order matches the
/// C layout so a `*mut Cpu` shim can point at the C `cpu` global.
/// `v_flag` is the C `V` flag; `v` is the C SIMD register file.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool, // C `V`
    pub v: [[u64; 2]; 32],
}

/// Result of attempting one instruction in this slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dp2Outcome {
    /// Decoded and executed; caller advances `pc` by 4.
    Executed,
    /// Encoding does not belong to this slice; keep decoding.
    NotMatched,
    /// Encoding matched this slice's mask but is unallocated here
    /// (C: `goto undef`). Terminal: do not try other decoders.
    Undefined,
}

/// `mask_sz` (`interp.c:7`): full width for `sf=1`, low 32 bits else.
pub fn mask_sz(sf: bool) -> u64 {
    if sf { u64::MAX } else { 0xFFFF_FFFF }
}

impl Cpu {
    /// `get_reg` (`interp.c:5`): register 31 is SP if `use_sp`, else
    /// XZR/WZR (0); 32-bit reads zero-extend the low half.
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let v = self.x[r as usize];
        if sf { v } else { v as u32 as u64 }
    }

    /// `set_reg` (`interp.c:6`): register 31 writes SP only if
    /// `use_sp`, otherwise the write is discarded (XZR/WZR).
    pub fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, v: u64) {
        if r == 31 {
            if use_sp {
                self.sp = v;
            }
            return;
        }
        self.x[r as usize] = if sf { v } else { v as u32 as u64 };
    }

    /// `set_nz` (`interp.c:8`): sets only N and Z.
    fn set_nz(&mut self, r: u64, sf: bool) {
        let r = r & mask_sz(sf);
        self.z = r == 0;
        self.n = if sf { r >> 63 == 1 } else { (r >> 31) & 1 == 1 };
    }

    /// `do_add` (`interp.c:9-18`): add/subtract at the operand size,
    /// setting NZCV exactly as C when `setf` is set.
    fn do_add(&mut self, a0: u64, b0: u64, sf: bool, setf: bool, issub: bool) -> u64 {
        let m = mask_sz(sf);
        let a = a0 & m;
        let b = b0 & m;
        let r = if issub { a.wrapping_sub(b) } else { a.wrapping_add(b) } & m;
        if setf {
            self.c = if issub { a >= b } else { r < a };
            let sign = if sf { 63 } else { 31 };
            let (sa, sb, sr) = (
                (a >> sign) & 1 == 1,
                (b >> sign) & 1 == 1,
                (r >> sign) & 1 == 1,
            );
            self.v_flag = if issub {
                sa != sb && sr != sa
            } else {
                sa == sb && sr != sa
            };
            self.set_nz(r, sf);
        }
        r
    }
}

// ---------------------------------------------------------------------
// CRC32 helpers (ARM pseudocode; not present in the C source)
// ---------------------------------------------------------------------

/// Reflected IEEE polynomial (normal form 0x04C1_1DB7).
pub const CRC32_IEEE_REVERSED: u32 = 0xEDB8_8320;
/// Reflected Castagnoli polynomial (normal form 0x1EDC_6F41).
pub const CRC32C_REVERSED: u32 = 0x82F6_3B78;

/// One CRC32 step over `bits` (8/16/32/64) LSB-first data bits:
/// `state = acc ^ data`, then `bits` rounds of
/// `state = (state >> 1) ^ (poly if state&1)`. `data` is masked to
/// `bits` first. E.g. CRC32B of `acc=0, val=1` is `0x7707_3096`.
pub fn crc32_update(acc: u32, data: u64, bits: u32, reversed_poly: u32) -> u32 {
    debug_assert!(matches!(bits, 8 | 16 | 32 | 64));
    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let mut state = acc as u64 ^ (data & mask);
    let poly = reversed_poly as u64;
    for _ in 0..bits {
        state = if state & 1 == 1 {
            (state >> 1) ^ poly
        } else {
            state >> 1
        };
    }
    state as u32
}

// ---------------------------------------------------------------------
// Data-processing (2-source): interp.c:294-309 + CRC32 extension
// ---------------------------------------------------------------------

/// DP2 base mask/value (`interp.c:295`): bits 30-21 fixed
/// (`0 0 11010110` with `sf`=bit31 and `S`=bit29==0 in the mask).
const DP2_MASK: u32 = 0x7FE0_0000;
const DP2_VALUE: u32 = 0x1AC0_0000;

/// Execute a DP 2-source instruction if `insn` matches the DP2 mask.
///
/// Register discipline follows C: `Rn`/`Rm` are read with
/// `use_sp=false` (31 == XZR/WZR), `Rd` written with `use_sp=false`
/// (31 discards). Divide-by-zero yields 0 for both UDIV and SDIV
/// (ARM semantics, guarded in C at `interp.c:301-302`); signed
/// overflow (`INT_MIN / -1`) wraps to `INT_MIN` via `wrapping_div`
/// (computing the 32-bit case in `i64` then truncating in `set_reg`
/// gives the same `0x8000_0000` result). Shift amounts are taken
/// modulo the operand width (`b % bits`), as in C. Flags are never
/// touched. `pc` is not advanced.
pub fn exec_dp2(cpu: &mut Cpu, insn: u32) -> Dp2Outcome {
    if insn & DP2_MASK != DP2_VALUE {
        return Dp2Outcome::NotMatched;
    }
    let sf = (insn >> 31) & 1 == 1;
    let opcode = (insn >> 10) & 0x3F;
    let rm = (insn >> 16) & 31;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;

    let mut a = cpu.get_reg(rn, sf, false);
    let mut b = cpu.get_reg(rm, sf, false);
    if !sf {
        a &= 0xFFFF_FFFF;
        b &= 0xFFFF_FFFF;
    }
    let bits: u64 = if sf { 64 } else { 32 };

    let r: u64 = match opcode {
        2 => {
            // UDIV
            if b == 0 { 0 } else { a / b }
        }
        3 => {
            // SDIV
            let (sa, sb): (i64, i64) = if sf {
                (a as i64, b as i64)
            } else {
                (a as u32 as i32 as i64, b as u32 as i32 as i64)
            };
            if sb == 0 {
                0
            } else {
                sa.wrapping_div(sb) as u64
            }
        }
        8 => a << ((b % bits) as u32),  // LSLV
        9 => a >> ((b % bits) as u32),  // LSRV
        10 => {
            // ASRV
            let sa: i64 = if sf { a as i64 } else { a as u32 as i32 as i64 };
            (sa >> ((b % bits) as u32)) as u64
        }
        11 => {
            // RORV: rotate within the operand width. C rotated in
            // u64 and let set_reg(sf=0) truncate; rotating at the
            // exact width is identical after that truncation.
            let s = (b % bits) as u32;
            if sf {
                a.rotate_right(s)
            } else {
                (a as u32).rotate_right(s) as u64
            }
        }
        16..=23 => {
            // CRC32B/H/W/X (16-19, IEEE) and CRC32CB/CH/CW/CX
            // (20-23, Castagnoli). sz = opcode & 3 sets the data
            // size; sf must be set exactly for the 64-bit form.
            let sz = opcode & 3;
            if (sz == 3) != sf {
                return Dp2Outcome::Undefined;
            }
            let poly = if opcode >= 20 {
                CRC32C_REVERSED
            } else {
                CRC32_IEEE_REVERSED
            };
            let crc = crc32_update(a as u32, b, 8 << sz, poly);
            // Destination/accumulator are always 32-bit (Wd/Wn),
            // even for CRC32X whose data source is Xm.
            cpu.set_reg(rd, false, false, crc as u64);
            return Dp2Outcome::Executed;
        }
        _ => return Dp2Outcome::Undefined,
    };
    cpu.set_reg(rd, sf, false, r);
    Dp2Outcome::Executed
}

// ---------------------------------------------------------------------
// Flag-setting ADD/SUB shifted register: interp.c:221-231 (S=1 only)
// ---------------------------------------------------------------------

/// ADD/SUB shifted-register base mask/value (`interp.c:222`).
const ADDSUB_SHIFTED_MASK: u32 = 0x1F20_0000;
const ADDSUB_SHIFTED_VALUE: u32 = 0x0B00_0000;

/// Execute an ADDS/SUBS (shifted register) instruction if `insn`
/// matches the ADD/SUB shifted encoding with `S=1` (this includes
/// CMP/CMN when `Rd==31`). `S=0` forms are `NotMatched` (other
/// slice). As in C: `Rm` is read as XZR when 31 (never SP), `Rn`
/// uses SP when 31, shift type 3 is `Undefined`, the shift amount
/// is masked to 5 bits for 32-bit forms, and `Rd==31` discards the
/// result while `do_add(.., setf=true, ..)` still sets NZCV. `pc`
/// is not advanced.
pub fn exec_adds_subs_shifted(cpu: &mut Cpu, insn: u32) -> Dp2Outcome {
    if insn & ADDSUB_SHIFTED_MASK != ADDSUB_SHIFTED_VALUE {
        return Dp2Outcome::NotMatched;
    }
    let s = (insn >> 29) & 1 == 1;
    if !s {
        return Dp2Outcome::NotMatched;
    }
    let sf = (insn >> 31) & 1 == 1;
    let sub = (insn >> 30) & 1 == 1;
    let shift = (insn >> 22) & 3;
    let rm = (insn >> 16) & 31;
    let mut amt = (insn >> 10) & 0x3F;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;

    // Rm==31 reads XZR (0) here, regardless of the shift applied.
    let mut b = cpu.get_reg(rm, sf, false);
    if !sf {
        amt &= 31;
    }
    match shift {
        0 => b <<= amt,
        1 => b >>= amt,
        2 => {
            let sb: i64 = if sf { b as i64 } else { b as u32 as i32 as i64 };
            b = (sb >> amt) as u64;
        }
        _ => return Dp2Outcome::Undefined, // shift type 3: C `goto undef`
    }
    let r = cpu.do_add(cpu.get_reg(rn, sf, true), b, sf, true, sub);
    if rd != 31 {
        // S=1 AND Rd==31 already excluded: CMP/CMN write nothing.
        cpu.set_reg(rd, sf, true, r);
    }
    Dp2Outcome::Executed
}

/// Try this slice's decoders in C order (add/sub-shifted precedes
/// DP2 in `interp.c`; the masks are disjoint). A matched-but-
/// unallocated encoding returns `Dp2Outcome::Undefined` immediately.
pub fn try_exec(cpu: &mut Cpu, insn: u32) -> Dp2Outcome {
    match exec_adds_subs_shifted(cpu, insn) {
        Dp2Outcome::NotMatched => exec_dp2(cpu, insn),
        other => other,
    }
}

// ---------------------------------------------------------------------
// C ABI shims for the integrator (no foreign symbols required).
// Return codes kept distinct from the C `undef` exit code 126,
// which the eventual caller maps `Undefined` to (cf. slice 03).
// ---------------------------------------------------------------------

pub const DP2_EXECUTED: i32 = 1;
pub const DP2_NOT_MATCHED: i32 = 0;
pub const DP2_UNDEFINED: i32 = -1;
pub const DP2_NULL_CPU: i32 = -2;

fn outcome_code(o: Dp2Outcome) -> i32 {
    match o {
        Dp2Outcome::Executed => DP2_EXECUTED,
        Dp2Outcome::NotMatched => DP2_NOT_MATCHED,
        Dp2Outcome::Undefined => DP2_UNDEFINED,
    }
}

/// # Safety
/// `cpu` must be null or point to a valid `Cpu` (e.g. the C global).
#[no_mangle]
pub extern "C" fn tl_exec_dp2(cpu: *mut Cpu, insn: u32) -> i32 {
    if cpu.is_null() {
        return DP2_NULL_CPU;
    }
    outcome_code(exec_dp2(unsafe { &mut *cpu }, insn))
}

/// # Safety
/// `cpu` must be null or point to a valid `Cpu`.
#[no_mangle]
pub extern "C" fn tl_exec_adds_subs_shifted(cpu: *mut Cpu, insn: u32) -> i32 {
    if cpu.is_null() {
        return DP2_NULL_CPU;
    }
    outcome_code(exec_adds_subs_shifted(unsafe { &mut *cpu }, insn))
}

/// # Safety
/// `cpu` must be null or point to a valid `Cpu`.
#[no_mangle]
pub extern "C" fn tl_try_exec_slice05(cpu: *mut Cpu, insn: u32) -> i32 {
    if cpu.is_null() {
        return DP2_NULL_CPU;
    }
    outcome_code(try_exec(unsafe { &mut *cpu }, insn))
}
