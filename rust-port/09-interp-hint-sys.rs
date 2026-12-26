// Slice 09: HINT/barrier/PAC-hint (incl. BTI), MRS/MSR/SYS, and SVC dispatch.
//
// C sources ported:
// - `src/interp.c:45-54` — `svc_emulate()` (the syscall trap entry: macOS BSD
//   traps arrive with the SYS number in `x16`, arguments in `x0...`).
// - `src/interp.c:110-124` — the first decode blocks of `run_interp()`:
//   HINT/barriers/PAC hint-space, then MRS/MSR/SYS, then SVC, BRK and HLT.
// - `src/interp.c:5-6` — `get_reg()`/`set_reg()`, insofar as MRS uses them.
// - `src/tl.h:61-63` — `Cpu` layout and the `tl_tcb_ptr` declaration
//   (its `_Thread_local` storage is in `src/hostcall.c:30`).
//
// Semantic notes preserved from the C (do not "fix" these while integrating):
// - Decode order matters: the HINT/barrier mask is a subset of the MRS/MSR
//   class mask, so HINT must be tested first, exactly as in C.
// - The MRS/MSR mask `0xFFC00000 == 0xD5000000` is deliberately broad: it also
//   captures SYS/SYSL/MSR-immediate encodings. `L` (bit 21) set writes a
//   result register (0, or the TCB pointer for TPIDR_EL0); clear is ignored.
// - Only TPIDR_EL0 (`0xD53BD040`, Rt masked out) yields a non-zero value.
//   Its backing store is a lazily `calloc(1, 4096)`ed, never-freed block.
// - SVC numbers have the macOS syscall class stripped (`& 0x00FFFFFF`);
//   only SYS_exit (1), SYS_write (4) and SYS_read (3) are implemented.
//
// TODOs (integration):
// - Merge the locally defined `Cpu`, `CPU`, `TL_TCB_PTR` and the `extern "C"`
//   block with the shared definitions from the other slices; this file is
//   intentionally self-contained until then.
// - Call `try_dispatch_hint_sys` from `run_interp` at the position of C
//   lines 111-124 (after fetch, before ADR/ADRP): `Advanced` -> `continue`,
//   `Terminate(126)` -> `return 126`, `NotHandled` -> fall through.
// - Broadening the SVC syscall surface (or decoding individual HINT/BTI/PAC
//   sub-opcodes) is feature work beyond this port: in C they are all no-ops
//   or `-1`/`126`, and that behaviour is preserved here.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::io::{self, Write};
use std::os::raw::c_int;
use std::ptr;

/// Process/host calls used by the C code, declared directly (no libc crate).
/// Signatures mirror the C declarations on the target (LP64 Darwin):
/// `calloc(nmemb, size)` -> `void *`, `exit` is noreturn,
/// `read`/`write` return `ssize_t` (`isize` here).
extern "C" {
    fn calloc(count: usize, size: usize) -> *mut c_void;
    fn exit(status: c_int) -> !;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
}

/// Guest CPU state. Mirrors `Cpu` in `src/tl.h:61`; `simd` is C's `v[32][2]`
/// (the flag field `V` keeps the name `v`, so the vectors are renamed).
/// A fresh value is all-zero, matching the zero-initialised C thread-local.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
    pub simd: [[u64; 2]; 32],
}

impl Cpu {
    pub const fn new() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            n: false,
            z: false,
            c: false,
            v: false,
            simd: [[0; 2]; 32],
        }
    }

    /// Port of `get_reg` (`interp.c:5`): register 31 reads as SP when
    /// `use_sp`, otherwise as XZR (0). With `sf == false` the value is
    /// truncated to 32 bits; callers only pass `r` in `0..=31` (the C code
    /// passes `insn & 31`), so the register-31 case is handled first.
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let value = self.x[r as usize];
        if sf {
            value
        } else {
            value as u32 as u64
        }
    }

    /// Port of `set_reg` (`interp.c:6`): writes to register 31 go to SP when
    /// `use_sp` and are discarded otherwise (MRS to X31 allocates the TCB
    /// but drops the value, as in C). With `sf == false` only the low
    /// 32 bits are stored, zero-extended.
    pub fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, value: u64) {
        if r == 31 {
            if use_sp {
                self.sp = value;
            }
            return;
        }
        self.x[r as usize] = if sf { value } else { value as u32 as u64 };
    }
}

thread_local! {
    /// Mirrors `_Thread_local unsigned char *tl_tcb_ptr` (`tl.h:63`,
    /// defined in `hostcall.c:30`): lazily allocated, never freed.
    pub static TL_TCB_PTR: Cell<*mut u8> = Cell::new(ptr::null_mut());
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

/// `run_interp` exit code for instructions this slice terminates on
/// (unimplemented SVC, BRK, HLT), as in C's `return 126`.
pub const INTERP_EXIT_CODE: i32 = 126;

// ---- HINT / barriers / PAC hint-space (incl. BTI) -------------------------
// C: `(insn & 0xFFFFF000) == 0xD5032000 || (insn & 0xFFFFF000) == 0xD5033000`
// The low 12 bits (hint number / CRm / op2 space) are ignored entirely, so
// NOP/YIELD/WFE/WFI/SEV/SEVL, DSB/DMB/ISB/CLREX, PAC hints and BTI all
// collapse to the same no-op. No state other than PC changes.

pub const HINT_BARRIER_MASK: u32 = 0xFFFF_F000;
pub const HINT_BASE: u32 = 0xD503_2000;
pub const BARRIER_BASE: u32 = 0xD503_3000;

pub const fn is_hint_barrier_pac_hint(insn: u32) -> bool {
    insn & HINT_BARRIER_MASK == HINT_BASE || insn & HINT_BARRIER_MASK == BARRIER_BASE
}

/// Handler for the HINT/barrier block: advance PC, change nothing else.
pub fn handle_hint_barrier_pac_hint(cpu: &mut Cpu, next_pc: u64) {
    cpu.pc = next_pc;
}

// ---- MRS / MSR / SYS -------------------------------------------------------
// C: `(insn & 0xFFC00000) == 0xD5000000`; bit 21 (`L`) set means MRS.

pub const MRS_MSR_SYS_MASK: u32 = 0xFFC0_0000;
pub const MRS_MSR_SYS_BASE: u32 = 0xD500_0000;
/// TPIDR_EL0 read: `MRS Xt, TPIDR_EL0`. Rt (bits 4-0) is masked out.
pub const MRS_TPIDR_EL0_MASK: u32 = 0xFFFF_FFE0;
pub const MRS_TPIDR_EL0: u32 = 0xD53B_D040;
pub const TCB_SIZE: usize = 4096;

pub const fn is_mrs_msr_sys(insn: u32) -> bool {
    insn & MRS_MSR_SYS_MASK == MRS_MSR_SYS_BASE
}

/// Bit 21 (`L`) within the MRS/MSR/SYS class; only meaningful together
/// with `is_mrs_msr_sys` (as in C, where it is tested inside that branch).
pub const fn is_mrs(insn: u32) -> bool {
    (insn >> 21) & 1 != 0
}

pub const fn is_mrs_tpidr_el0(insn: u32) -> bool {
    insn & MRS_TPIDR_EL0_MASK == MRS_TPIDR_EL0
}

/// Handler for the MRS/MSR/SYS block. `tl_tcb_ptr` is the caller's TCB slot
/// (C's thread-local). MRS writes `set_reg(Rt, 64-bit, no-SP, val)` where
/// `val` is 0 for every system register except TPIDR_EL0, which lazily
/// `calloc(1, 4096)`s the slot on first use (on allocation failure the slot
/// stays null, `val` is 0, and the next TPIDR_EL0 read retries — as in C).
/// MSR (and SYS with `L` clear) writes nothing. PC advances either way.
pub fn handle_mrs_msr_sys(
    cpu: &mut Cpu,
    tl_tcb_ptr: &mut *mut u8,
    insn: u32,
    next_pc: u64,
) {
    if is_mrs(insn) {
        let mut val: u64 = 0;
        if is_mrs_tpidr_el0(insn) {
            if tl_tcb_ptr.is_null() {
                // SAFETY: `calloc(1, 4096)` as in C; the result is a valid
                // 4096-byte zeroed allocation or null on failure.
                *tl_tcb_ptr = unsafe { calloc(1, TCB_SIZE) } as *mut u8;
            }
            val = (*tl_tcb_ptr) as usize as u64;
        }
        cpu.set_reg(insn & 31, true, false, val);
    }
    cpu.pc = next_pc;
}

// ---- SVC trap entry (`svc_emulate`, interp.c:45-54) ------------------------
// macOS BSD syscall trap: number in `x16` (SYS_xxx class bits stripped),
// arguments in `x0...`. C implements only exit/read/write; anything else
// prints a diagnostic and returns -1, which the call site turns into 126.

pub const SYSCALL_NR_MASK: u64 = 0x00FF_FFFF;
pub const SYS_EXIT: u64 = 1;
pub const SYS_READ: u64 = 3;
pub const SYS_WRITE: u64 = 4;

/// Port of `svc_emulate`. Returns 0 on a handled read/write, -1 for an
/// unimplemented number. SYS_exit never returns (C `exit((int)x0)`).
/// Buffers are passed through as raw addresses exactly as C does — no
/// validity checks — and only `x0` and the C flag are touched on success
/// or failure of read/write; N/Z/V are left alone, as in C.
pub fn svc_emulate(cpu: &mut Cpu) -> i32 {
    let nr = cpu.x[16] & SYSCALL_NR_MASK;
    match nr {
        SYS_EXIT => {
            // C: `exit((int)cpu.x[0])` — truncated to `int`, noreturn.
            // SAFETY: `exit` does not return.
            unsafe { exit(cpu.x[0] as c_int) }
        }
        SYS_WRITE => {
            // SAFETY: pointer/size are the guest's x1/x2, passed through
            // to the host `write` exactly as the C code passes them.
            let r = unsafe {
                write(
                    cpu.x[0] as c_int,
                    cpu.x[1] as *const c_void,
                    cpu.x[2] as usize,
                )
            };
            cpu.x[0] = r as u64;
            cpu.c = r < 0;
            0
        }
        SYS_READ => {
            // SAFETY: as for SYS_WRITE, arguments pass through unchecked.
            let r = unsafe {
                read(cpu.x[0] as c_int, cpu.x[1] as *mut c_void, cpu.x[2] as usize)
            };
            cpu.x[0] = r as u64;
            cpu.c = r < 0;
            0
        }
        _ => {
            log_line(format!(
                "tl-run: unimplemented svc syscall {} at pc={}",
                nr,
                alt_hex(cpu.pc)
            ));
            -1
        }
    }
}

// ---- Exception-generation dispatch (SVC/BRK/HLT, interp.c:121-124) --------
// C masks imm16 out entirely: `(insn & 0xFFE0001F) == base`.

pub const EXCEPTION_GENERATION_MASK: u32 = 0xFFE0_001F;
pub const SVC_BASE: u32 = 0xD400_0001;
pub const BRK_BASE: u32 = 0xD420_0000;
pub const HLT_BASE: u32 = 0xD440_0000;

pub const fn is_svc(insn: u32) -> bool {
    insn & EXCEPTION_GENERATION_MASK == SVC_BASE
}

pub const fn is_brk(insn: u32) -> bool {
    insn & EXCEPTION_GENERATION_MASK == BRK_BASE
}

pub const fn is_hlt(insn: u32) -> bool {
    insn & EXCEPTION_GENERATION_MASK == HLT_BASE
}

/// Outcome of `try_dispatch_hint_sys`, mapping onto C's `continue` /
/// `return 126` / fall-through in the interpreter loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintSysOutcome {
    /// Not a HINT/barrier, MRS/MSR/SYS, SVC, BRK or HLT; keep decoding.
    NotHandled,
    /// Handled; `cpu.pc` already holds the next PC. `continue` the loop.
    Advanced,
    /// Stop interpreting. Carries the `run_interp` return code (126).
    Terminate(i32),
}

/// The combined decode block from `interp.c:111-124`, in C order.
/// `pc` is the address of `insn` (`cpu.pc` at fetch, used in BRK/HLT
/// diagnostics) and `next_pc` is `pc + 4`.
pub fn try_dispatch_hint_sys(
    cpu: &mut Cpu,
    tl_tcb_ptr: &mut *mut u8,
    insn: u32,
    pc: u64,
    next_pc: u64,
) -> HintSysOutcome {
    // HINT / barriers / PAC hint-space (incl. BTI): no-op.
    if is_hint_barrier_pac_hint(insn) {
        handle_hint_barrier_pac_hint(cpu, next_pc);
        return HintSysOutcome::Advanced;
    }
    // MRS/MSR/SYS: MRS returns 0 (or TCB for TPIDR_EL0), MSR ignored.
    if is_mrs_msr_sys(insn) {
        handle_mrs_msr_sys(cpu, tl_tcb_ptr, insn, next_pc);
        return HintSysOutcome::Advanced;
    }
    // SVC: negative emulation result stops the interpreter with 126.
    if is_svc(insn) {
        if svc_emulate(cpu) < 0 {
            return HintSysOutcome::Terminate(INTERP_EXIT_CODE);
        }
        cpu.pc = next_pc;
        return HintSysOutcome::Advanced;
    }
    if is_brk(insn) {
        log_line(format!("tl-run: BRK at pc={}", alt_hex(pc)));
        return HintSysOutcome::Terminate(INTERP_EXIT_CODE);
    }
    if is_hlt(insn) {
        log_line(format!("tl-run: HLT at pc={}", alt_hex(pc)));
        return HintSysOutcome::Terminate(INTERP_EXIT_CODE);
    }
    HintSysOutcome::NotHandled
}

/// `svc_emulate` against this thread's C-mirroring `CPU` (convenience
/// wrapper mirroring the C global; prefer the explicit-`&mut Cpu` form).
pub fn svc_emulate_current() -> i32 {
    CPU.with(|cpu| svc_emulate(&mut cpu.borrow_mut()))
}

/// `try_dispatch_hint_sys` against this thread's `CPU`/`TL_TCB_PTR`
/// (mirrors the C globals `cpu`/`tl_tcb_ptr`).
pub fn try_dispatch_hint_sys_current(insn: u32, pc: u64, next_pc: u64) -> HintSysOutcome {
    CPU.with(|cpu| {
        TL_TCB_PTR.with(|tcb| {
            let mut tcb_ptr = tcb.get();
            let outcome = try_dispatch_hint_sys(
                &mut cpu.borrow_mut(),
                &mut tcb_ptr,
                insn,
                pc,
                next_pc,
            );
            tcb.set(tcb_ptr);
            outcome
        })
    })
}

/// Formats like C's `%#llx`: `0x` prefix except for zero, which prints `0`.
fn alt_hex(value: u64) -> String {
    if value == 0 {
        String::from("0")
    } else {
        format!("{value:#x}")
    }
}

/// Writes one diagnostic line to stderr, ignoring write failure as C
/// ignores `fprintf`'s return value.
fn log_line(text: String) {
    let _ = writeln!(io::stderr(), "{text}");
}
