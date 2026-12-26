//! Slice 18 -- FMOV scalar GPR<->SIMD transfers and Move-wide moves.
//!
//! C sources ported:
//! - `src/tl.h:61-62`  -- `Cpu` layout and `_Thread_local Cpu cpu`.
//! - `src/interp.c:5-7` -- `get_reg` / `set_reg` / `mask_sz`.
//! - `src/interp.c:29-31` -- `get_v128` / `set_v128` (element/lane 0 is the
//!   low half: `cpu.v[r][0]` is bits 63:0, `cpu.v[r][1]` is bits 127:64).
//! - `src/interp.c:209-220` -- Move wide: `MOVZ` / `MOVN` / `MOVK`
//!   (the MOV-immediate family).
//! - `src/interp.c:716-725` -- FMOV (scalar) GPR <-> SIMD transfers:
//!   to-GP (`dir == 6`, FMOV Wd,Sn / Xd,Dn) and from-GP (`dir == 7`,
//!   FMOV Sn,Wn / Dn,Xn), for `type == 0` (32-bit S/W) and `type == 1`
//!   (64-bit D/X).
//!
//! TODOs / integration notes:
//! - Dispatcher contract: `Handled` means the C block ran and did
//!   `cpu.pc = next; continue;` -- `pc` itself is owned by the caller.
//!   `Undef` means the C block reached `goto undef`. `NotMatched` means
//!   the C block's condition failed and execution fell through to the
//!   next decoder block; the caller must keep trying later blocks.
//! - Ordering: in C, Move wide (line 209) precedes FMOV (line 716), and
//!   FMOV must be tried before the scalar-FP block at `interp.c:1047`,
//!   whose `bits15:10 == 0` conversion arm would otherwise send the
//!   `dir == 6|7` codes (38/39) to `undef`.
//! - Top-half FMOV: contrary to the slice title's parenthetical, no
//!   top-half variant is decoded in C. The FMOV block requires
//!   `bits15:10 == 0`; encodings with `bits15:10 != 0` (e.g. the
//!   FMOV Xd,Dn[1] top-half form) fall through and eventually hit
//!   `undef` at `interp.c:1146`. That behaviour is preserved here
//!   (`NotMatched`) rather than inventing a decode C does not have.
//! - `sf` vs `type` mismatch (e.g. FMOV Xd,Sn: `sf=1, type=0`) is not
//!   validated in C: `type` selects how many low bits are extracted,
//!   `sf` selects the GPR write width. Preserved as-is.
//! - From-GP with `rn == 31`: C reads `cpu.x[rn]` directly (not
//!   `get_reg`), and `x[31]` is one past the `x[31]` array, i.e. the
//!   adjacent `sp` field in the `Cpu` layout. Preserved via
//!   `fmov_from_gp_source`; decide on integration whether architectural
//!   XZR/SP handling should replace this C quirk.
//! - `Cpu`/`CPU`/`get_reg`/`set_reg`/`get_v128`/`set_v128` are duplicated
//!   locally per-slice (as in the sibling slices); the thread-local `CPU`
//!   here mirrors C `_Thread_local Cpu cpu` and is replaced by the shared
//!   definition on integration. No `extern "C"` calls are needed: this
//!   slice is pure register manipulation.
//! - Not duplicated here (other slices own them in C): MOV (register)
//!   alias = ORR shifted-register (`interp.c:247-258`), MOV (bitmask
//!   immediate) alias = ORR immediate (`interp.c:190-208`), and the
//!   ASIMD modified-immediate MOVI/MVNI/FMOV-immediate block
//!   (`interp.c:683-715`).
//!
//! Encoding examples (verified against the C masks below):
//! - FMOV W0,S0 = `0x1E26_0000`, FMOV S0,W0 = `0x1E27_0000`
//! - FMOV X0,D0 = `0x9E66_0000`, FMOV D0,X0 = `0x9E67_0000`
//! - MOVZ X0,#imm16,LSL#16 = `0xD2A0_0000 | imm16 << 5`

use std::cell::RefCell;

/// Guest CPU state, layout-compatible with `Cpu` in `src/tl.h:61`.
/// Field order must stay: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`, `v[32][2]`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub flag_n: bool,
    pub flag_z: bool,
    pub flag_c: bool,
    pub flag_v: bool,
    /// SIMD registers; `v[r][0]` holds bits 63:0, `v[r][1]` bits 127:64.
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

/// Outcome of trying one C decoder block, mirroring its control flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Block executed; C does `cpu.pc = next; continue;`.
    Handled,
    /// Block condition failed; C falls through to the next block.
    NotMatched,
    /// Block reached `goto undef` (caller reports and returns 126).
    Undef,
}

/// `mask_sz` (`interp.c:7`): all-ones for 64-bit, low 32 bits for 32-bit.
pub fn mask_sz(sf: bool) -> u64 {
    if sf {
        u64::MAX
    } else {
        0xFFFF_FFFF
    }
}

/// `get_reg` (`interp.c:5`): register 31 reads as SP if `use_sp`, else 0;
/// 32-bit reads zero-extend the low word.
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

/// `set_reg` (`interp.c:6`): register 31 is SP only if `use_sp`, otherwise
/// the write is discarded (XZR); 32-bit writes zero-extend.
pub fn set_reg(cpu: &mut Cpu, r: u32, sf: bool, use_sp: bool, val: u64) {
    if r == 31 {
        if use_sp {
            cpu.sp = val;
        }
        return;
    }
    cpu.x[r as usize] = if sf { val } else { val as u32 as u64 };
}

/// `get_v128` (`interp.c:30`): lane 0 is the low bits, so
/// `v[r][0]` becomes bits 63:0 and `v[r][1]` bits 127:64 (little-endian).
pub fn get_v128(cpu: &Cpu, r: u32) -> u128 {
    let lo = cpu.v[r as usize][0];
    let hi = cpu.v[r as usize][1];
    (lo as u128) | ((hi as u128) << 64)
}

/// `set_v128` (`interp.c:31`): inverse of `get_v128`; writes all 128 bits.
pub fn set_v128(cpu: &mut Cpu, r: u32, val: u128) {
    cpu.v[r as usize] = [val as u64, (val >> 64) as u64];
}

/// Exact FMOV (scalar) GPR<->SIMD predicate from `interp.c:717-719`:
/// outer `(insn & 0x7F000000) == 0x1E000000 && bit21`, then inner
/// `bits15:10 == 0 && dir in {6,7} && type in {0,1}`.
pub fn fmov_scalar_gpr_simd_matches(insn: u32) -> bool {
    (insn & 0x7F00_0000) == 0x1E00_0000
        && ((insn >> 21) & 1) != 0
        && ((insn >> 10) & 0x3F) == 0
        && matches!((insn >> 16) & 0x1F, 6 | 7)
        && matches!((insn >> 22) & 3, 0 | 1)
}

/// From-GP source read, mirroring C's direct `cpu.x[rn]` at
/// `interp.c:722`. See the header TODO: `rn == 31` reads the `sp`
/// slot that follows `x[31]` in the C struct layout.
fn fmov_from_gp_source(cpu: &Cpu, rn: u32) -> u64 {
    if rn == 31 {
        cpu.sp
    } else {
        cpu.x[rn as usize]
    }
}

/// FMOV (scalar) GPR <-> SIMD transfer (`interp.c:716-725`).
///
/// - `dir == 6` (to GP): `type == 0` takes the low 32 bits of Vn,
///   `type == 1` the low 64 bits; written via
///   `set_reg(rd, sf, false, ..)` so `sf` controls truncation/XZR.
/// - `dir == 7` (from GP): `type == 0` zero-extends `(uint32_t)Xn`,
///   `type == 1` zero-extends the full `Xn`; `set_v128` clears the
///   remaining upper bits of Vd. The transfer is bit-exact: no
///   float reinterpretation is involved.
pub fn exec_fmov_scalar_gpr_simd(cpu: &mut Cpu, insn: u32) -> Step {
    if !fmov_scalar_gpr_simd_matches(insn) {
        return Step::NotMatched;
    }
    let sf = ((insn >> 31) & 1) != 0;
    let ty = (insn >> 22) & 3;
    let dir = (insn >> 16) & 0x1F;
    let rn = (insn >> 5) & 0x1F;
    let rd = insn & 0x1F;

    if dir == 6 {
        // to GP: FMOV Wd, Sn / Xd, Dn
        let bits = get_v128(cpu, rn);
        let val: u64 = if ty == 0 {
            bits as u32 as u64
        } else {
            bits as u64
        };
        set_reg(cpu, rd, sf, false, val);
    } else {
        // from GP (dir == 7): FMOV Sn, Wn / Dn, Xn
        debug_assert_eq!(dir, 7);
        let src = fmov_from_gp_source(cpu, rn);
        let val: u128 = if ty == 0 {
            src as u32 as u128
        } else {
            src as u128
        };
        set_v128(cpu, rd, val);
    }
    Step::Handled
}

/// Move-wide predicate from `interp.c:210`: `((insn >> 23) & 0x3F) == 0x25`.
pub fn move_wide_matches(insn: u32) -> bool {
    ((insn >> 23) & 0x3F) == 0x25
}

/// Move wide -- MOVZ/MOVN/MOVK (`interp.c:209-220`).
///
/// `opc == 2` MOVZ inserts `imm16 << hw*16` zeroing the rest,
/// `opc == 0` MOVN inserts the complement, `opc == 3` MOVK merges into
/// the current destination halfword; `opc == 1` is `undef`, as is any
/// 32-bit form with `hw >= 2`. The result is masked and stored through
/// `set_reg(rd, sf, false, ..)`.
pub fn exec_move_wide(cpu: &mut Cpu, insn: u32) -> Step {
    if !move_wide_matches(insn) {
        return Step::NotMatched;
    }
    let sf = ((insn >> 31) & 1) != 0;
    let opc = (insn >> 29) & 3;
    let hw = (insn >> 21) & 3;
    let imm = (insn >> 5) & 0xFFFF;
    let rd = insn & 0x1F;

    if !sf && hw >= 2 {
        return Step::Undef;
    }
    let sh = hw * 16;
    let shifted = (imm as u64) << sh;
    let val: u64 = match opc {
        2 => shifted, // MOVZ
        0 => !shifted, // MOVN
        3 => {
            // MOVK
            let cur = get_reg(cpu, rd, sf, false);
            (cur & !(0xFFFF_u64 << sh)) | shifted
        }
        _ => return Step::Undef,
    };
    set_reg(cpu, rd, sf, false, val & mask_sz(sf));
    Step::Handled
}

/// Slice entry point: try Move wide first, then the FMOV transfers,
/// mirroring C block order (`interp.c:209` before `interp.c:716`).
/// The encodings are disjoint, so the order only matters for keeping
/// `Undef` (Move-wide invalid forms) distinct from fall-through.
pub fn exec_fmov_transfers_and_move_wide(cpu: &mut Cpu, insn: u32) -> Step {
    match exec_move_wide(cpu, insn) {
        Step::NotMatched => exec_fmov_scalar_gpr_simd(cpu, insn),
        step => step,
    }
}

/// Combined slice step against the thread-local `CPU` (see above).
pub fn exec_fmov_transfers_and_move_wide_on_thread_cpu(insn: u32) -> Step {
    CPU.with(|cpu| exec_fmov_transfers_and_move_wide(&mut *cpu.borrow_mut(), insn))
}
