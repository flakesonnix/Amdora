// Slice 19: SIMD load/store single register -- unsigned immediate,
// unscaled / pre-index / post-index, and register-offset forms
// (LDR/STR B/H/S/D/Q and the FP/SIMD scalar single-register transfers).
//
// C sources ported:
//   - src/interp.c:777-806  the handler block in `run_interp`
//     (`((insn>>24)&0x3F)==0x3D || ==0x3C`): bytes computation from
//     size/opc, unsigned-imm scaling, register-offset extend + scale,
//     imm9 unscaled/pre/post addressing, fault-armed `memcpy` load/store
//     under `sigsetjmp`, and post-index/pre-index writeback.
//   - src/interp.c:5-6      `get_reg` / `set_reg` (31 == SP-or-ZR).
//   - src/interp.c:30-31    `get_v128` / `set_v128` (lane 0 = low bits).
//   - src/interp.c:108      `next = pc + 4` (supplied by the caller).
//   - src/tl.h:35           `sext` (sign-extension helper).
//   - src/tl.h:40-43,61-62  fault globals and the `Cpu` layout.
//   - src/memory.c:11-17,151 storage and `fault_handler` context for
//     the `g_fault_jb` / `g_fault_armed` / `g_fault_addr` / `g_cur_pc`
//     globals used by the fault-armed copies below. Unlike `rd_mem` /
//     `wr_mem` (memory.c:153-177), this C block has no `in_regions`
//     fast path: every transfer goes through `sigsetjmp` + `memcpy`.
//
// TODOs (merge-time; shared items are duplicated locally on purpose):
//   1. Replace the local `Cpu`, `get_reg`/`set_reg`, `sext`, and
//      `get_v128`/`set_v128` definitions with the shared ones, and
//      splice `exec_neon_ldst_single` into `run_interp` in place of the
//      C block: `Handled` replaces `cpu.pc = next; continue;`,
//      `Undef` replaces `goto undef` (the caller owns the error report
//      and exit code 126), `NotMatching` falls through to the next
//      decoder block, as the C `if` not firing does.
//   2. TLS: the C fault globals are `_Thread_local` (tl.h:40-43). The
//      extern statics declared here are plain statics; at merge time
//      declare them with a TLS-correct mechanism (or port memory.c's
//      storage to Rust `thread_local!`, as slices 20/52 do locally and
//      98-globals.rs does with its `FAULT_JB`/`FAULT_ARMED` cells) so
//      this code and `fault_handler` share the same per-thread cells.
//      All guarded-copy sites must switch together: there is exactly
//      one shared jump buffer. Likewise
//      verify `SigJmpBuf` capacity against C `sizeof(sigjmp_buf)` on
//      the target (Darwin arm64: 49 `int`s = 196 bytes; the opaque
//      buffer below is deliberately oversized. Storage stays C-owned).
//   3. `sigsetjmp`/`siglongjmp` across Rust frames: the fault branch
//      reads only the extern globals and diverges via C `exit(139)`,
//      exactly as in C. Keep that invariant when merging -- do not let
//      any `Drop` type or Rust local changed after `sigsetjmp` be used
//      on the longjmp path.
//   4. Encoding laxness preserved faithfully from C (revisit against
//      the ARM ARM only if intentionally tightening the whole port):
//      (a) for `size != 0`, `opc` bit 1 is ignored entirely
//          (`is_load` is `opc & 1` only); bit 1 matters only for the
//          `size == 0` 128-bit case (`opc` 2/3);
//      (b) in the `0x3C` class with bit 21 == 0, `mode == 0b10` falls
//          through as a plain unscaled offset with no writeback
//          instead of UNDEF;
//      (c) register-offset options outside {2, 3, 6, 7} are UNDEF here
//          (stricter than the GP handler at interp.c:981-985).

use std::ffi::c_void;
use std::os::raw::{c_char, c_int};

/// Guest CPU state. Layout mirrors `Cpu` in src/tl.h:61
/// (`uint64_t x[31]; uint64_t sp, pc; bool N, Z, C, V; uint64_t v[32][2];`).
/// The `V` flag is named `v_flag` to avoid colliding with the vector
/// register file `v`; field names do not affect the `repr(C)` layout.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool,
    /// Vector registers; `v[r][0]` is the low 64 bits (lane 0).
    pub v: [[u64; 2]; 32],
}

/// src/interp.c:5. Register 31 reads as SP when `use_sp`, else as ZR (0);
/// with `sf == false` the 32-bit value is zero-extended.
pub fn get_reg(cpu: &Cpu, r: usize, sf: bool, use_sp: bool) -> u64 {
    if r == 31 {
        return if use_sp { cpu.sp } else { 0 };
    }
    let v = cpu.x[r];
    if sf {
        v
    } else {
        v as u32 as u64
    }
}

/// src/interp.c:6. Register 31 writes SP only when `use_sp` (otherwise
/// the write is discarded; reads as ZR); `sf == false` keeps the low
/// 32 bits, zero-extended.
pub fn set_reg(cpu: &mut Cpu, r: usize, sf: bool, use_sp: bool, v: u64) {
    if r == 31 {
        if use_sp {
            cpu.sp = v;
        }
        return;
    }
    cpu.x[r] = if sf { v } else { v as u32 as u64 };
}

/// src/tl.h:35. Sign-extend the low `bits` of `v` to a full `i64`.
/// (`bits` is 9 or 32 in this handler; `bits >= 64` is the identity.)
pub fn sext(v: u64, bits: u32) -> i64 {
    debug_assert!((1..=64).contains(&bits));
    if bits >= 64 {
        return v as i64;
    }
    let shift = 64 - bits;
    ((v << shift) as i64) >> shift
}

/// src/interp.c:30. Lane 0 is the low bits, matching the C `memcpy`
/// into an `unsigned __int128` on the (little-endian) target.
pub fn get_v128(cpu: &Cpu, r: usize) -> u128 {
    ((cpu.v[r][1] as u128) << 64) | cpu.v[r][0] as u128
}

/// src/interp.c:31. Inverse of `get_v128`.
pub fn set_v128(cpu: &mut Cpu, r: usize, v: u128) {
    cpu.v[r][0] = v as u64;
    cpu.v[r][1] = (v >> 64) as u64;
}

/// Opaque `sigjmp_buf` (C storage, declared in src/tl.h:40).
/// Darwin arm64 needs 49 `int`s (196 bytes); 512 bytes of `u64`
/// storage is deliberately oversized -- see TODO 2.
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
    fn memcpy(dest: *mut c_void, src: *const c_void, n: usize) -> *mut c_void;
    fn fprintf(stream: *mut CFile, format: *const c_char, ...) -> c_int;
    fn exit(status: c_int) -> !;

    /// C `stderr` stream, for the fault message.
    static mut __stderrp: *mut CFile;
    /// `_Thread_local sigjmp_buf` (src/tl.h:40, src/memory.c:11).
    static mut g_fault_jb: SigJmpBuf;
    /// `_Thread_local volatile sig_atomic_t` (src/tl.h:41, memory.c:11);
    /// `sig_atomic_t` is `int` on the target. Always accessed volatile.
    static mut g_fault_armed: c_int;
    /// `_Thread_local uint64_t` (src/tl.h:42, src/memory.c:13).
    static g_fault_addr: u64;
    /// `_Thread_local uint64_t` (src/tl.h:43, src/memory.c:151).
    static g_cur_pc: u64;
}

const FAULT_READING_FMT: &[u8] =
    b"tl-run: guest memory fault reading %#llx at pc=%#llx\n\0";
const FAULT_WRITING_FMT: &[u8] =
    b"tl-run: guest memory fault writing %#llx at pc=%#llx\n\0";

/// src/interp.c:797 / 801 fault exit: report with the C format string
/// and `exit(139)`. Runs on the `siglongjmp` return from `sigsetjmp`,
/// so it must read only the extern globals (volatile reads below) and
/// never return.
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

/// Guarded load copy, mirroring src/interp.c:796-798:
/// `sigsetjmp` first, then arm, `memcpy`, disarm. There is no
/// `in_regions` shortcut in this block.
///
/// # Safety
/// `dest` must be writable for `bytes` bytes. `addr` is a raw guest
/// address and may be unaligned or inaccessible -- an access fault is
/// the expected, handled outcome (the C fault handler longjmps back
/// here and `fault_exit` terminates the process).
unsafe fn copy_from_guest_guarded(dest: *mut u8, addr: u64, bytes: usize) {
    unsafe {
        if sigsetjmp(std::ptr::addr_of_mut!(g_fault_jb), 1) != 0 {
            fault_exit(FAULT_READING_FMT);
        }
        std::ptr::addr_of_mut!(g_fault_armed).write_volatile(1);
        memcpy(
            dest.cast::<c_void>(),
            addr as *const c_void,
            bytes,
        );
        std::ptr::addr_of_mut!(g_fault_armed).write_volatile(0);
    }
}

/// Guarded store copy, mirroring src/interp.c:800-802.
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
        memcpy(
            addr as *mut c_void,
            src.cast::<c_void>(),
            bytes,
        );
        std::ptr::addr_of_mut!(g_fault_armed).write_volatile(0);
    }
}

/// Outcome of one dispatch step, mirroring the C `continue` vs
/// `goto undef` exits of the block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonLdStSingleOutcome {
    /// Instruction executed; `cpu.pc` has been set to `next_pc`.
    Handled,
    /// Not this class (the C `if` at interp.c:778 did not fire); the
    /// caller should fall through to the next decoder block. No guest
    /// state has been modified.
    NotMatching,
    /// This class, but an encoding the C block rejects with
    /// `goto undef`. No guest state has been modified.
    Undef,
}

/// The C dispatch guard (src/interp.c:778): bits 29-24 are `111101`
/// (0x3D, unsigned-immediate) or `111100` (0x3C, unscaled/pre/post and
/// register-offset).
pub fn is_neon_ldst_single(insn: u32) -> bool {
    let class = (insn >> 24) & 0x3F;
    class == 0x3D || class == 0x3C
}

/// Transfer size in bytes (src/interp.c:783):
/// `(size==0 && (opc>>1)==1) ? 16 : (1<<size)`. I.e. `size==0, opc=2`
/// is a 16-byte store and `size==0, opc=3` a 16-byte load (the Q
/// forms); otherwise `1<<size` (1/2/4/8 bytes) regardless of `opc`.
pub fn neon_ldst_single_transfer_bytes(size: u32, opc: u32) -> usize {
    if size == 0 && (opc >> 1) == 1 {
        16
    } else {
        1usize << size
    }
}

/// Execute one SIMD load/store single-register instruction
/// (src/interp.c:777-806).
///
/// On `Handled`, `cpu.pc` is set to `next_pc` (the caller's
/// `pc + 4`). On `Undef` no guest state has been modified, matching
/// the C `goto undef` paths, which occur before any register or
/// memory write. On `NotMatching` (class guard fails) nothing is
/// touched either.
pub fn exec_neon_ldst_single(
    cpu: &mut Cpu,
    insn: u32,
    next_pc: u64,
) -> NeonLdStSingleOutcome {
    if !is_neon_ldst_single(insn) {
        return NeonLdStSingleOutcome::NotMatching;
    }

    let size = (insn >> 30) & 3;
    let opc = (insn >> 22) & 3;
    let is_unsigned = ((insn >> 24) & 0x3F) == 0x3D;
    let rn = ((insn >> 5) & 31) as usize;
    let rt = (insn & 31) as usize;
    let base = get_reg(cpu, rn, true, true);
    let bytes = neon_ldst_single_transfer_bytes(size, opc);

    // Fixed bit-21 bug (preserved): the unsigned-immediate form is
    // selected by the 0x3D class alone, checked FIRST. In that form
    // bits 21-10 are imm12, so bit 21 is imm12 bit 11 -- gating the
    // unsigned form on `bit21 == 0` (or testing bit 21 for the
    // register-offset form before the class) misdecodes any
    // `imm12 >= 0x800` as a register-offset access. The bit-21 test
    // below is therefore reachable only in the 0x3C class, where
    // bit 21 distinguishes register-offset (1) from imm9 forms (0).
    //
    // `writeback` is `Some(off)` only for pre/post-index forms,
    // which is exactly the C condition
    // `!is_unsigned && (mode==1 || mode==3)` at interp.c:804: the
    // unsigned form never writes back, and the register-offset form
    // has `mode == 2` (enforced below) with `off == 0`.
    let (addr, writeback): (u64, Option<i64>) = if is_unsigned {
        let imm12 = ((insn >> 10) & 0xFFF) as u64;
        let shift = if bytes == 16 { 4 } else { size };
        (base.wrapping_add(imm12 << shift), None)
    } else if (insn >> 21) & 1 != 0 {
        // Register-offset form (0x3C class, bit 21 set).
        if (insn >> 10) & 3 != 2 {
            return NeonLdStSingleOutcome::Undef;
        }
        let rm = ((insn >> 16) & 31) as usize;
        let opt = (insn >> 13) & 7;
        let s_bit = (insn >> 12) & 1;
        // Rm==31 reads ZR here (direct `cpu.x` access in C, not
        // `get_reg`): SP is never the offset register.
        let mut rv = if rm == 31 { 0 } else { cpu.x[rm] };
        match opt {
            2 => rv = rv as u32 as u64,        // UXTW: zero-extend Wm
            3 => {}                            // LSL/UXTX: full Xm
            6 => rv = sext(rv, 32) as u64,     // SXTW: sign-extend Wm
            7 => {}                            // SXTX: full Xm
            _ => return NeonLdStSingleOutcome::Undef,
        }
        let shift: u32 = if s_bit == 0 {
            0
        } else {
            match bytes {
                16 => 4,
                8 => 3,
                4 => 2,
                2 => 1,
                _ => 0,
            }
        };
        (base.wrapping_add(rv << shift), None)
    } else {
        // Unscaled (mode 0), post-index (mode 1), pre-index (mode 3).
        // Mode 2 also lands here in C (see TODO 4b): plain offset,
        // no writeback. Post-index accesses the base address itself;
        // the writeback happens after the transfer, below.
        let off = sext(((insn >> 12) & 0x1FF) as u64, 9);
        let mode = (insn >> 10) & 3;
        let addr = if mode == 1 {
            base
        } else {
            base.wrapping_add(off as u64)
        };
        let writeback = if mode == 1 || mode == 3 {
            Some(off)
        } else {
            None
        };
        (addr, writeback)
    };

    let is_load = opc & 1 != 0;
    if is_load {
        // Zero-filled buffer first (interp.c:796): a sub-16-byte load
        // zeroes the upper bytes of Vt rather than merging into it.
        let mut buf = [0u8; 16];
        unsafe {
            copy_from_guest_guarded(buf.as_mut_ptr(), addr, bytes);
        }
        set_v128(cpu, rt, u128::from_le_bytes(buf));
    } else {
        // Snapshot Vt before the guarded copy (interp.c:800-802), as
        // in C; only the low `bytes` bytes reach guest memory.
        let buf = get_v128(cpu, rt).to_le_bytes();
        unsafe {
            copy_to_guest_guarded(addr, buf.as_ptr(), bytes);
        }
    }

    if let Some(off) = writeback {
        set_reg(cpu, rn, true, true, base.wrapping_add(off as u64));
    }
    cpu.pc = next_pc;
    NeonLdStSingleOutcome::Handled
}
