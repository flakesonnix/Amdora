//! Slice 32 — Advanced SIMD load/store structure: `LD1`/`ST1` whole-register
//! ×1–×4, `LD1R` replicate, and single-lane `LD1`/`ST1 {Vt.T}[i]`.
//!
//! Spec: `agents-next/15-simd-ld1multi.md` (§§0–4 semantics and encodings,
//! §6 decoder sketch). The spec's insertion point is named `src/tl.c`; in
//! the current tree that code lives in `src/interp.c`, so line refs below
//! are to `interp.c`.
//!
//! C coverage ported (helpers and conventions that already exist in C):
//! - `src/tl.h:61` — `Cpu` layout, reproduced locally as [`Cpu`] below.
//! - `src/interp.c:5-6` — `get_reg` / `set_reg` (base/writeback with
//!   `use_sp == 1` so register 31 is `sp`; post-index register with
//!   `use_sp == 0`).
//! - `src/interp.c:30-40` — `get_v128` / `set_v128` / `get_elem` /
//!   `set_elem` (128-bit vector value with lane 0 in the low bits; here
//!   a `u128` converted from the two `u64` limbs of [`Cpu::v`]).
//! - `src/interp.c:777-805` — the guarded single-`memcpy` fault style of
//!   the SIMD `LDR`/`STR Q` block (spec §0/§6 cites this as
//!   `tl.c:1914-1936`): one staged copy in each direction, never
//!   per-element memory calls, armed with `sigsetjmp(g_fault_jb)` /
//!   `g_fault_armed` and exiting 139 on a guest fault. The arming, the
//!   fault report, and the exit are ported below (`guest_read` /
//!   `guest_write`, fault globals from `src/tl.h:40-43`, storage in
//!   `src/memory.c:11-17,151`).
//! - `src/interp.c:726-744` — the "SIMD load/store pair" block, the
//!   anchor the spec (§6) inserts this handler immediately before.
//!
//! Not present in C: there is currently **no** `LD1`/`ST1` structure
//! handler at all in `src/interp.c` — neither the whole-register ×1–×4
//! forms, nor `LD1R`, nor the single-lane forms. Those encodings fall
//! through every block to `undef:` (`src/interp.c:1154`, exit 126); what
//! exists is single-register `LDR`/`STR Q` unsigned-immediate `3dc00000`
//! style encodings and the SIMD pair block above (spec §1). The decode
//! and execution logic here is therefore ported from the spec's §6
//! sketch, not from existing C handler code.
//!
//! Implemented per spec §2–§4:
//! - Whole-register `LD1`/`ST1` ×1–×4 (`opcode` 7/A/6/2), `N` ascending
//!   chunks mapped to registers `Rt, Rt+1, …` wrapping modulo 32 (§2.1,
//!   §2.3).
//! - `Q=0` loads zero-extend: bits 127:64 of each destination are 0;
//!   `Q=0` stores read only the low 64 bits (§2.3).
//! - `LD1R` replicate (§3) and single-lane `LD1`/`ST1` with untouched
//!   lanes preserved in both directions — bit 30 is a lane-index bit
//!   there, not `Q` (§4).
//! - Post-index immediate (`Rm=31` is the marker, never a register;
//!   amount is `total` for multi, `esize` for replicate/lane) and
//!   post-index register (original `Xm` value, so `Rm=Rn` and negative
//!   offsets work), with `Rn=31` meaning `sp` (§2.2).
//! - Loads commit no destination register until the single staged read
//!   completes; stores gather every source register into the staging
//!   buffer before the single write (§2.3).
//!
//! TODOs (verify at integration — spec/C semantics preserved as written):
//! - Integrate into the `run_interp` dispatch immediately before the
//!   "SIMD load/store pair" block (`src/interp.c:726`), confirming no
//!   earlier ASIMD block shadows these words. On
//!   [`NeonLdStStructOutcome::Undef`] reproduce the C `undef:` behaviour
//!   (diagnostic + exit 126, CPU untouched including `pc`); on
//!   [`NeonLdStStructOutcome::Fallthrough`] continue to the sibling
//!   `LD2`–`LD4` handler / eventual `undef:` — never treat fallthrough
//!   as executed. This slice advances `pc` itself (`pc + 4`, wrapping,
//!   mirroring C `next = pc + 4` at `interp.c:108`); if the integrator
//!   supplies `next`, adapt accordingly.
//! - Fault globals are C `_Thread_local` (`src/tl.h:40-43`); the
//!   `extern` statics declared here are plain statics. At merge time
//!   declare them with a TLS-correct mechanism (or port `memory.c`'s
//!   storage to Rust `thread_local!`, as slices 20/52/98 do locally)
//!   so this code and `fault_handler` share the same per-thread
//!   cells — all guarded-copy sites switch together (one shared jump
//!   buffer). Likewise verify `SigJmpBuf` capacity against C
//!   `sizeof(sigjmp_buf)` on the target (Darwin arm64: 49 `int`s =
//!   196 bytes; the opaque buffer below is deliberately oversized,
//!   storage stays C-owned). Keep the slice-19 invariant: the fault
//!   branch reads only the extern globals and diverges via C
//!   `exit(139)`, exactly as in C — no `Drop` type or Rust local
//!   changed after `sigsetjmp` may be touched on the longjmp path.
//! - Replace the local [`Cpu`], `CPU`, `get_reg`, `set_reg`, `get_v128`,
//!   `set_v128`, `get_elem`, and `set_elem` with the shared definitions
//!   once all slices are integrated; every slice currently defines its
//!   own copies and they must be deduplicated (names here intentionally
//!   match slices 04/16 so the merge is mechanical).
//! - `LD2`/`ST2`/`LD3`/`ST3`/`LD4`/`ST4`, `LD2R`–`LD4R`, and lane forms
//!   of `LD2`–`LD4` are the sibling spec (spec §1): the multi-class
//!   ones decode here as [`NeonLdStStructOutcome::Fallthrough`], the
//!   single-structure ones (`LD2R` = `4d60c145`, lane `LD2` =
//!   `0d600545` — bit 21 set) as
//!   [`NeonLdStStructOutcome::NotMatched`]; either way the CPU is
//!   untouched and the integrator continues dispatch (ultimately
//!   `undef:` 126 until that spec lands). Note the §6-sketch precedence preserved
//!   here: `post=0` with `Rm≠0` is [`NeonLdStStructDecode::ReservedRm`]
//!   for the whole class, checked before the sibling fallthrough —
//!   confirm with the sibling spec whether that ordering still holds
//!   once `LD2`–`LD4` shares the block.
//! - Guest-side tests (spec §7: round-trips incl. misaligned and wrap,
//!   intrinsic-lowering audit, `LD1R`/`Q=0` zeroing, post-index
//!   incl. `Rm=Rn` and negative offset, lane preservation, negatives)
//!   belong in `tests-src/neon_test.c` at integration time and are not
//!   part of this file. The assembler-verified anchor words of spec
//!   §2–§4 can be checked against the `encode_*` helpers below.

use std::cell::RefCell;
use std::os::raw::{c_char, c_int, c_void};

/// Opaque C `sigjmp_buf` (`src/memory.c:11` storage). The buffer is
/// deliberately oversized (512 bytes ≥ Darwin arm64's 196) — see the
/// module-level TLS/`sizeof` TODO.
#[repr(C, align(8))]
#[allow(dead_code)]
pub struct SigJmpBuf {
    _storage: [u64; 64],
}

/// Opaque C `FILE`, only ever used behind the `stderr` pointer.
#[repr(C)]
#[allow(dead_code)]
pub struct CFile {
    _opaque: [u8; 0],
}

extern "C" {
    fn sigsetjmp(env: *mut SigJmpBuf, savesigs: c_int) -> c_int;
    /// `memcpy` from libc, exactly as called by the C handlers.
    fn memcpy(dest: *mut c_void, src: *const c_void, n: usize) -> *mut c_void;
    fn fprintf(stream: *mut CFile, format: *const c_char, ...) -> c_int;
    fn exit(status: c_int) -> !;

    /// C `stderr` stream, for the fault message.
    static mut __stderrp: *mut CFile;
    /// `_Thread_local sigjmp_buf` (`src/tl.h:40`, `src/memory.c:11`).
    static mut g_fault_jb: SigJmpBuf;
    /// `_Thread_local volatile sig_atomic_t` (`src/tl.h:41`,
    /// `src/memory.c:11`); `sig_atomic_t` is `int` on the target.
    /// Always accessed volatile.
    static mut g_fault_armed: c_int;
    /// `_Thread_local uint64_t` (`src/tl.h:42`, `src/memory.c:13`).
    static g_fault_addr: u64;
    /// `_Thread_local uint64_t` (`src/tl.h:43`, `src/memory.c:151`).
    static g_cur_pc: u64;
}

const FAULT_READING_FMT: &[u8] =
    b"tl-run: guest memory fault reading %#llx at pc=%#llx\n\0";
const FAULT_WRITING_FMT: &[u8] =
    b"tl-run: guest memory fault writing %#llx at pc=%#llx\n\0";

/// Fault exit of `src/interp.c:797` / `:801` (and spec §6): report
/// with the C format string and `exit(139)`. Runs on the `siglongjmp`
/// return from `sigsetjmp`, so it reads only the extern globals
/// (volatile reads) and never returns.
///
/// # Safety
/// Called only from the fault branch of the guarded-copy helpers.
unsafe fn fault_exit(format: &[u8]) -> ! {
    unsafe {
        let fault_addr = std::ptr::addr_of!(g_fault_addr).read_volatile();
        let cur_pc = std::ptr::addr_of!(g_cur_pc).read_volatile();
        let stream = std::ptr::addr_of!(__stderrp).read();
        // `%#llx` arguments are `unsigned long long` == `u64` here.
        let _ = fprintf(stream, format.as_ptr().cast::<c_char>(), fault_addr, cur_pc);
        exit(139)
    }
}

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

/// Port of `get_reg(r, sf, use_sp)` (`src/interp.c:5`).
/// Register 31 reads as `sp` when `use_sp`, otherwise as XZR (0);
/// 32-bit reads zero-extend the low word.
pub fn get_reg(cpu: &Cpu, r: u32, sf: bool, use_sp: bool) -> u64 {
    if r == 31 {
        return if use_sp { cpu.sp } else { 0 };
    }
    let value = cpu.x[r as usize];
    if sf { value } else { value & 0xFFFF_FFFF }
}

/// Port of `set_reg(r, sf, use_sp, v)` (`src/interp.c:6`).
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

/// Port of `get_v128(r)` (`src/interp.c:30`): register `r` (masked to
/// 5 bits) as a `u128`, lane 0 in the low bits.
pub fn get_v128(cpu: &Cpu, r: u32) -> u128 {
    let limbs = cpu.v[(r & 31) as usize];
    (limbs[0] as u128) | ((limbs[1] as u128) << 64)
}

/// Port of `set_v128(r, v)` (`src/interp.c:31`): store `v` into
/// register `r & 31`, lane 0 in the low bits.
pub fn set_v128(cpu: &mut Cpu, r: u32, v: u128) {
    let r = (r & 31) as usize;
    cpu.v[r][0] = v as u64;
    cpu.v[r][1] = (v >> 64) as u64;
}

/// Element mask of `esz` bytes, as in C `get_elem`/`set_elem`
/// (`src/interp.c:32-40`): all ones for 8-byte elements.
const fn elem_mask(esz: u32) -> u64 {
    if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    }
}

/// Port of `get_elem(v, idx, esz)` (`src/interp.c:32-35`): element
/// `idx` of `esz` bytes from `v`, lane 0 low; 0 if past the top.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return 0;
    }
    ((v >> sh) as u64) & elem_mask(esz)
}

/// Port of `set_elem(v, idx, esz, val)` (`src/interp.c:36-40`):
/// `v` with element `idx` of `esz` bytes replaced by `val`
/// (truncated to `esz` bytes), all other elements preserved.
/// The C original has no range guard (its shifts would be UB past
/// bit 127); decoded lanes are always in range, and out-of-range
/// indices here return `v` unchanged instead.
pub fn set_elem(v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return v;
    }
    let m = elem_mask(esz);
    let mask = (m as u128) << sh;
    (v & !mask) | (((val & m) as u128) << sh)
}

/// Little-endian `u64` from up to 8 staged bytes, zero-padded —
/// the `memcpy(&val, stage, esize)` of the C sketch, with the
/// remaining bytes implicitly zero.
fn load_le(bytes: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    buf[..bytes.len()].copy_from_slice(bytes);
    u64::from_le_bytes(buf)
}

/// `u128` from up to 16 staged bytes (little-endian, lane 0 low),
/// zero-extended — the per-register zeroed 16-byte temp of the C
/// sketch, which is what makes `Q=0` loads zero bits 127:64.
fn v128_from_bytes(bytes: &[u8]) -> u128 {
    let mut z = [0u8; 16];
    z[..bytes.len()].copy_from_slice(bytes);
    u128::from_le_bytes(z)
}

/// Guarded load copy, mirroring `src/interp.c:796-798`: `sigsetjmp`
/// first, then arm, one `memcpy`, disarm.
///
/// # Safety
/// `dest` must be writable for `bytes` bytes. `addr` is a raw guest
/// address (a host pointer, as C's `(void *)(uintptr_t)addr`) and
/// may be unaligned or inaccessible — an access fault is the
/// expected, handled outcome: the C fault handler longjmps back
/// here and `fault_exit` terminates the process with exit 139.
unsafe fn copy_from_guest_guarded(dest: *mut u8, addr: u64, bytes: usize) {
    unsafe {
        if sigsetjmp(std::ptr::addr_of_mut!(g_fault_jb), 1) != 0 {
            fault_exit(FAULT_READING_FMT);
        }
        std::ptr::addr_of_mut!(g_fault_armed).write_volatile(1);
        memcpy(dest.cast::<c_void>(), addr as *const c_void, bytes);
        std::ptr::addr_of_mut!(g_fault_armed).write_volatile(0);
    }
}

/// Guarded store copy, mirroring `src/interp.c:800-802`.
///
/// # Safety
/// `src` must be readable for `bytes` bytes. `addr` is a raw guest
/// address and may be unaligned or inaccessible; see
/// `copy_from_guest_guarded`.
unsafe fn copy_to_guest_guarded(addr: u64, src: *const u8, bytes: usize) {
    unsafe {
        if sigsetjmp(std::ptr::addr_of_mut!(g_fault_jb), 1) != 0 {
            fault_exit(FAULT_WRITING_FMT);
        }
        std::ptr::addr_of_mut!(g_fault_armed).write_volatile(1);
        memcpy(addr as *mut c_void, src.cast::<c_void>(), bytes);
        std::ptr::addr_of_mut!(g_fault_armed).write_volatile(0);
    }
}

/// The one staged guest read: a single guarded `memcpy` of
/// `stage.len()` bytes from guest address `addr` (spec §2.3/§6 —
/// the failure-atomic half of the transfer: no destination commits
/// until this returns).
fn guest_read(addr: u64, stage: &mut [u8]) {
    unsafe {
        copy_from_guest_guarded(stage.as_mut_ptr(), addr, stage.len());
    }
}

/// The one staged guest write: a single guarded `memcpy` of
/// `stage` to guest address `addr`. Same contract as
/// `copy_from_guest_guarded`.
fn guest_write(addr: u64, stage: &[u8]) {
    unsafe {
        copy_to_guest_guarded(addr, stage.as_ptr(), stage.len());
    }
}

/// Decode mask of the Advanced SIMD load/store structure class:
/// bit 31 = 0, bits 29–25 = `00110`, bit 21 = 0 (spec §2.1/§6).
pub const NEON_LDST_STRUCT_MASK: u32 = 0xBE20_0000;
/// Decode class value matching [`NEON_LDST_STRUCT_MASK`].
pub const NEON_LDST_STRUCT_CLASS: u32 = 0x0C00_0000;

/// True if `insn` is in the load/store structure class this slice
/// handles (bit 31 = 0, bits 29–25 = `00110`, bit 21 = 0). Membership
/// says nothing about whether the encoding is one of this slice's
/// forms — see [`decode_neon_ldst_struct`].
pub const fn is_neon_ldst_struct_class(insn: u32) -> bool {
    insn & NEON_LDST_STRUCT_MASK == NEON_LDST_STRUCT_CLASS
}

/// The transfer selected by the class bits of a decoded instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonLdStStructKind {
    /// Whole-register `LD1`/`ST1` ×`nreg` (multi-structure class,
    /// bit 24 = 0, spec §2): `nreg` consecutive registers starting at
    /// `Rt`, wrapping modulo 32, chunk `i` at address `base +
    /// i*regbytes`. `regbytes` is 8 for `Q=0`, 16 for `Q=1`;
    /// `total == nreg * regbytes` (≤ 64).
    Multi {
        nreg: u32,
        regbytes: u32,
        total: u32,
    },
    /// `LD1R` replicate (single-structure class, bit 24 = 1,
    /// `opcode = 1100`, `L = 1`, spec §3): one element of `esize`
    /// bytes loaded and replicated into every lane of the `regbytes`
    /// destination; `total == esize` (the post-index immediate).
    Replicate {
        esize: u32,
        regbytes: u32,
        total: u32,
    },
    /// Single-lane `LD1`/`ST1 {Vt.T}[lane]` (single-structure class,
    /// spec §4): one `esize`-byte element at `lane`; the register is
    /// always 128 bits wide and untouched lanes are preserved, both
    /// directions. `total == esize`.
    Lane { lane: u32, esize: u32, total: u32 },
}

impl NeonLdStStructKind {
    /// Bytes transferred (also the post-index immediate amount).
    pub const fn total(self) -> u32 {
        match self {
            Self::Multi { total, .. } => total,
            Self::Replicate { total, .. } => total,
            Self::Lane { total, .. } => total,
        }
    }
}

/// A decoded instruction of this slice, fields exactly as laid out
/// in spec §2.1 (shared by all three forms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeonLdStStructInsn {
    /// Bit 30 (`Q`): 1 → 128-bit registers, 0 → 64-bit. For
    /// [`NeonLdStStructKind::Lane`] this is a lane-index bit, not a
    /// width — the register is always 128 bits (spec §4).
    pub q: bool,
    /// Bit 24 (`T`): 0 = multiple-structure, 1 = single-structure.
    pub single: bool,
    /// Bit 23: 1 = post-indexed, 0 = plain `[Rn]`.
    pub post: bool,
    /// Bit 22 (`L`): 1 = load, 0 = store.
    pub load: bool,
    /// Bits 20–16: post-index register; 31 under `post=1` is the
    /// immediate marker, never a register (spec §2.2).
    pub rm: u32,
    /// Bits 15–12: register count for [`NeonLdStStructKind::Multi`]
    /// (Table 2), else the replicate code `1100` or part of the
    /// lane-index encoding.
    pub opcode: u32,
    /// Bits 11–10: element size log2 (`esize = 1 << size`) for
    /// multi/replicate; low lane-index bits for
    /// [`NeonLdStStructKind::Lane`].
    pub size: u32,
    /// Bits 9–5: base register (31 = `sp`).
    pub rn: u32,
    /// Bits 4–0: first (or only) vector register.
    pub rt: u32,
    /// The selected transfer.
    pub kind: NeonLdStStructKind,
}

impl NeonLdStStructInsn {
    /// Bytes transferred = post-index immediate amount: `total` for
    /// multi forms, `esize` for replicate/lane (spec §2.2/§3/§4).
    pub const fn total(self) -> u32 {
        self.kind.total()
    }
}

/// Result of decoding one word against this slice's class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonLdStStructDecode {
    /// Not in the load/store structure class (bit 31 set, bits 29–25
    /// not `00110`, or bit 21 set): another handler's word.
    NotInClass,
    /// In class but `post=0` with `Rm≠0` — a reserved field the
    /// assembler never emits; spec §2.2 policy (and the §6 sketch,
    /// checked first) is `undef`, not silent execution.
    ReservedRm,
    /// In class but a sibling form: `LD2`–`LD4`/`ST2`–`ST4` (other
    /// multi opcodes), or an unmatched single-structure pattern such
    /// as `opcode=1100` with `L=0`. The integrator must let the
    /// sibling handler (or `undef:`) take it — spec §6. (Sibling
    /// encodings with bit 21 set, e.g. `LD2R`, never enter the class
    /// and report [`NeonLdStStructDecode::NotInClass`] instead.)
    Fallthrough,
    /// A whole-register, replicate, or single-lane form of this slice.
    Insn(NeonLdStStructInsn),
}

/// Lane decoding of spec §4: `opc` is bits 15–12, `szf` bits 11–10,
/// `q_bit` is bit 30. Returns `(lane, esize)`, or `None` for the
/// sibling `LD2`–`LD4` lane/replicate patterns.
const fn decode_lane(q_bit: bool, opc: u32, szf: u32) -> Option<(u32, u32)> {
    let q = q_bit as u32;
    if opc < 2 {
        // B: bits15–12 = 000i, bits11–10 = idx[1:0]
        Some(((q << 3) | ((opc & 1) << 2) | szf, 1))
    } else if (opc == 4 || opc == 5) && (szf & 1) == 0 {
        // H: bits15–12 = 010i, bits11–10 = i0
        Some(((q << 2) | ((opc & 1) << 1) | (szf >> 1), 2))
    } else if (opc == 8 || opc == 9) && szf == 0 {
        // S: bits15–12 = 100i, bits11–10 = 00
        Some(((q << 1) | (opc & 1), 4))
    } else if opc == 8 && szf == 1 {
        // D: bits15–12 = 1000, bits11–10 = 01
        Some((q, 8))
    } else {
        None
    }
}

/// Decode `insn` per spec §2–§4 and the §6 class sketch. Order
/// mirrors the sketch: class predicate, reserved-`Rm` check,
/// multi opcode table, `LD1R` (`opcode=1100, L=1`) before the
/// generic lane arm, everything else falls through.
pub fn decode_neon_ldst_struct(insn: u32) -> NeonLdStStructDecode {
    if !is_neon_ldst_struct_class(insn) {
        return NeonLdStStructDecode::NotInClass;
    }
    let q = (insn >> 30) & 1 != 0;
    let single = (insn >> 24) & 1 != 0;
    let post = (insn >> 23) & 1 != 0;
    let load = (insn >> 22) & 1 != 0;
    let rm = (insn >> 16) & 31;
    let opcode = (insn >> 12) & 15;
    let size = (insn >> 10) & 3;
    let rn = (insn >> 5) & 31;
    let rt = insn & 31;

    if !post && rm != 0 {
        return NeonLdStStructDecode::ReservedRm;
    }

    let regbytes = if q { 16 } else { 8 };
    let kind = if !single {
        // Table 2 (spec §2.1): 7→×1, A→×2, 6→×3, 2→×4; any other
        // opcode is LD2/ST2/LD3/ST3/LD4/ST4 — sibling territory.
        let nreg = match opcode {
            7 => 1,
            10 => 2,
            6 => 3,
            2 => 4,
            _ => return NeonLdStStructDecode::Fallthrough,
        };
        NeonLdStStructKind::Multi {
            nreg,
            regbytes,
            total: nreg * regbytes,
        }
    } else if opcode == 12 && load {
        // LD1R (spec §3). Tested before the lane arm, as in §6.
        let esize = 1u32 << size;
        NeonLdStStructKind::Replicate {
            esize,
            regbytes,
            total: esize,
        }
    } else {
        match decode_lane(q, opcode, size) {
            Some((lane, esize)) => NeonLdStStructKind::Lane {
                lane,
                esize,
                total: esize,
            },
            None => return NeonLdStStructDecode::Fallthrough,
        }
    };

    NeonLdStStructDecode::Insn(NeonLdStStructInsn {
        q,
        single,
        post,
        load,
        rm,
        opcode,
        size,
        rn,
        rt,
        kind,
    })
}

/// Table 2 (spec §2.1) in reverse: `opcode` field for `nreg`
/// whole registers, `None` outside 1–4.
pub const fn multi_opcode(nreg: u32) -> Option<u32> {
    match nreg {
        1 => Some(7),
        2 => Some(10),
        3 => Some(6),
        4 => Some(2),
        _ => None,
    }
}

/// Word constructor of spec §2.1 for whole-register `LD1`/`ST1`:
/// `(Q<<30)|(0x0C<<24)|(post<<23)|(L<<22)|(Rm<<16)|(opcode<<12)|
/// (size<<10)|(Rn<<5)|Rt`, with `L` from `load`. Returns `None`
/// for out-of-range fields (`nreg` ∉ 1–4, `size` > 3, any register
/// field > 31).
pub fn encode_ldst1_multi(
    q: bool,
    load: bool,
    post: bool,
    rm: u32,
    nreg: u32,
    size: u32,
    rn: u32,
    rt: u32,
) -> Option<u32> {
    if rm > 31 || size > 3 || rn > 31 || rt > 31 {
        return None;
    }
    let opcode = multi_opcode(nreg)?;
    Some(
        ((q as u32) << 30)
            | (0x0C << 24)
            | ((post as u32) << 23)
            | ((load as u32) << 22)
            | (rm << 16)
            | (opcode << 12)
            | (size << 10)
            | (rn << 5)
            | rt,
    )
}

/// Word constructor of spec §3 for `LD1R`:
/// `(Q<<30)|(0x0D<<24)|(post<<23)|(1<<22)|(Rm<<16)|(12<<12)|
/// (size<<10)|(Rn<<5)|Rt`. Returns `None` for out-of-range fields.
pub fn encode_ld1r(
    q: bool,
    post: bool,
    rm: u32,
    size: u32,
    rn: u32,
    rt: u32,
) -> Option<u32> {
    if rm > 31 || size > 3 || rn > 31 || rt > 31 {
        return None;
    }
    Some(
        ((q as u32) << 30)
            | (0x0D << 24)
            | ((post as u32) << 23)
            | (1 << 22)
            | (rm << 16)
            | (12 << 12)
            | (size << 10)
            | (rn << 5)
            | rt,
    )
}

/// Word constructor for single-lane `LD1`/`ST1 {Vt.T}[lane]`
/// (inverse of spec §4's extraction): bit 30 is the high
/// lane-index bit, bits 15–10 carry the remaining index bits per
/// element size `esize` ∈ {1, 2, 4, 8} with `lane` in range
/// (B < 16, H < 8, S < 4, D < 2). Returns `None` otherwise.
pub fn encode_ldst1_lane(
    load: bool,
    post: bool,
    rm: u32,
    esize: u32,
    lane: u32,
    rn: u32,
    rt: u32,
) -> Option<u32> {
    if rm > 31 || rn > 31 || rt > 31 {
        return None;
    }
    let (q_bit, opc, szf) = match esize {
        1 if lane < 16 => ((lane >> 3) & 1, (lane >> 2) & 1, lane & 3),
        2 if lane < 8 => ((lane >> 2) & 1, 4 | ((lane >> 1) & 1), (lane & 1) << 1),
        4 if lane < 4 => ((lane >> 1) & 1, 8 | (lane & 1), 0),
        8 if lane < 2 => (lane, 8, 1),
        _ => return None,
    };
    Some(
        (q_bit << 30)
            | (0x0D << 24)
            | ((post as u32) << 23)
            | ((load as u32) << 22)
            | (rm << 16)
            | (opc << 12)
            | (szf << 10)
            | (rn << 5)
            | rt,
    )
}

/// Outcome of attempting one load/store-structure instruction,
/// mirroring the C control flow (spec §6: `continue`, fallthrough
/// past the block, `goto undef`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonLdStStructOutcome {
    /// Instruction executed: transfer done, post-index writeback
    /// applied if `post`, `pc` advanced by 4.
    Executed,
    /// Not in the load/store structure class; CPU untouched.
    NotMatched,
    /// In class but a sibling form (`LD2`–`LD4` family); CPU
    /// untouched. The integrator must try the sibling handler
    /// next (spec §6 fallthrough), ultimately `undef:`.
    Fallthrough,
    /// In class with `post=0, Rm≠0` (reserved): C takes `goto
    /// undef` (exit 126); CPU untouched here, including `pc`.
    Undef,
}

/// Executes an already-decoded instruction: original base from
/// `Rn` (`sp` for 31), writeback amount computed from the original
/// `Rm` value **before** any register write (spec §2.2, so
/// `Rm=Rn` uses the pre-instruction value; `Rm=31` under `post`
/// is the immediate `total` marker and is never read as a
/// register). The transfer goes through one ≤64-byte staging
/// buffer with a single `memcpy` each way; loads commit no
/// destination until the read completes, stores gather all
/// sources before the write (spec §2.3). `pc` advances by 4
/// (wrapping) only on success.
///
/// `decoded` must come from [`decode_neon_ldst_struct`]; a
/// hand-built `Replicate` with `load=false` (no such encoding)
/// reports [`NeonLdStStructOutcome::Fallthrough`] untouched.
pub fn execute_decoded_neon_ldst_struct(
    cpu: &mut Cpu,
    d: &NeonLdStStructInsn,
) -> NeonLdStStructOutcome {
    // No ST1R exists: decode never yields this, guard anyway.
    match d.kind {
        NeonLdStStructKind::Replicate { .. } if !d.load => {
            return NeonLdStStructOutcome::Fallthrough;
        }
        _ => {}
    }

    let next = cpu.pc.wrapping_add(4);
    let total = d.kind.total() as usize;
    let base = get_reg(cpu, d.rn, true, true);
    let wb = if d.post {
        if d.rm == 31 {
            // Immediate post-index marker (spec §2.2): never
            // get_reg(31, …) — amount is fixed by the encoding.
            base.wrapping_add(total as u64)
        } else {
            // Original Xm, read before anything is written;
            // wrapping_add gives base + (int64_t)Xm.
            base.wrapping_add(get_reg(cpu, d.rm, true, false))
        }
    } else {
        0
    };

    let mut stage = [0u8; 64];
    if d.load {
        guest_read(base, &mut stage[..total]);
        match d.kind {
            NeonLdStStructKind::Multi {
                nreg, regbytes, ..
            } => {
                for i in 0..nreg {
                    // Register sequence wraps modulo 32 (spec §2.3);
                    // chunk i is zero-extended (Q=0 upper = 0).
                    let lo = (i * regbytes) as usize;
                    let hi = ((i + 1) * regbytes) as usize;
                    let v = v128_from_bytes(&stage[lo..hi]);
                    set_v128(cpu, (d.rt + i) & 31, v);
                }
            }
            NeonLdStStructKind::Replicate { esize, regbytes, .. } => {
                let val = load_le(&stage[..esize as usize]);
                let mut r = 0u128;
                for lane in 0..(regbytes / esize) {
                    r = set_elem(r, lane, esize, val);
                }
                set_v128(cpu, d.rt, r);
            }
            NeonLdStStructKind::Lane { lane, esize, .. } => {
                let val = load_le(&stage[..esize as usize]);
                let r = set_elem(get_v128(cpu, d.rt), lane, esize, val);
                set_v128(cpu, d.rt, r);
            }
        }
    } else {
        match d.kind {
            NeonLdStStructKind::Multi {
                nreg, regbytes, ..
            } => {
                for i in 0..nreg {
                    // Gather every source before the single write;
                    // Q=0 reads only the low 64 bits (regbytes < 16).
                    let b = get_v128(cpu, (d.rt + i) & 31).to_le_bytes();
                    let lo = (i * regbytes) as usize;
                    let hi = ((i + 1) * regbytes) as usize;
                    stage[lo..hi].copy_from_slice(&b[..regbytes as usize]);
                }
            }
            NeonLdStStructKind::Lane { lane, esize, .. } => {
                let val = get_elem(get_v128(cpu, d.rt), lane, esize);
                stage[..esize as usize]
                    .copy_from_slice(&val.to_le_bytes()[..esize as usize]);
            }
            NeonLdStStructKind::Replicate { .. } => unreachable!("guarded above"),
        }
        guest_write(base, &stage[..total]);
    }

    if d.post {
        set_reg(cpu, d.rn, true, true, wb);
    }
    cpu.pc = next;
    NeonLdStStructOutcome::Executed
}

/// Decode and, if `insn` is a whole-register / replicate /
/// single-lane `LD1`/`ST1`, execute it. Non-class and sibling
/// encodings leave `cpu` completely untouched (including `pc`),
/// as in the C sketch's fallthrough.
pub fn try_exec_neon_ldst_struct(cpu: &mut Cpu, insn: u32) -> NeonLdStStructOutcome {
    match decode_neon_ldst_struct(insn) {
        NeonLdStStructDecode::NotInClass => NeonLdStStructOutcome::NotMatched,
        NeonLdStStructDecode::ReservedRm => NeonLdStStructOutcome::Undef,
        NeonLdStStructDecode::Fallthrough => NeonLdStStructOutcome::Fallthrough,
        NeonLdStStructDecode::Insn(ref decoded) => {
            execute_decoded_neon_ldst_struct(cpu, decoded)
        }
    }
}

/// [`try_exec_neon_ldst_struct`] on the thread-local [`CPU`].
pub fn try_exec_neon_ldst_struct_on_thread_cpu(insn: u32) -> NeonLdStStructOutcome {
    CPU.with(|cpu| try_exec_neon_ldst_struct(&mut cpu.borrow_mut(), insn))
}
