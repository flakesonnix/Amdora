//! Slice 54: PAC stripping (`strip_pac_impl`) and the `MRS TPIDR_EL0`
//! TCB handling in the interpreter's MRS/MSR/SYS decode block.
//!
//! C sources ported:
//! - `src/memory.c:181` — `strip_pac_impl`:
//!   `b = a & 0x0000FFFFFFFFFFFF; return in_regions(b, 1) ? b : a;`
//! - `src/tl.h:56-58` — the `strip_pac` inline wrapper, which forwards
//!   verbatim to `strip_pac_impl`.
//! - `src/interp.c:112-120` — the MRS/MSR/SYS decode block of
//!   `run_interp`, specifically:
//!   `if ((insn & 0xFFC00000) == 0xD5000000) { if ((insn >> 21) & 1) {`
//!   `val = 0; if ((insn & 0xFFFFFFE0) == 0xD53BD040) { /* TPIDR_EL0 */`
//!   `if (!tl_tcb_ptr) tl_tcb_ptr = calloc(1, 4096);`
//!   `val = (uint64_t)(uintptr_t)tl_tcb_ptr; }`
//!   `set_reg(insn & 31, 1, 0, val); } cpu.pc = next; continue; }`
//! - `src/interp.c:6` — `set_reg`, insofar as the MRS destination write
//!   uses it (`sf = 1`, `use_sp = 0`, so Rt = 31 is discarded).
//! - `src/tl.h:61-63` — `Cpu` layout and the `tl_tcb_ptr` declaration
//!   (its `_Thread_local` definition is `src/hostcall.c:30`, the storage
//!   stays C-owned; see TODOs).
//! - `src/memory.c:125-145` — `in_regions`, referenced only: it answers
//!   "is `[a, a+sz)` inside one guest region" and is called as an
//!   `extern "C"` function, exactly as `strip_pac_impl` calls it.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - PAC strip is conditional: the 48-bit masked candidate `b` replaces
//!   the original only when `in_regions(b, 1)` holds. Otherwise the
//!   *original* `a` is returned with its top bits (PAC / tag) intact —
//!   never the masked value, never 0. This keeps host pointers handed
//!   back to the guest (whose stripped form is not a guest region)
//!   usable by the import dispatch in `run_interp`.
//! - The probe size is 1 byte, so a candidate pointing at the last byte
//!   of a guest region still counts as in-regions. For an already
//!   48-bit `a` (`b == a`) the check still runs but both branches agree.
//! - Every MRS to a non-TPIDR_EL0 system register reads as 0. TPIDR_EL0
//!   (`0xD53BD040`, Rt masked out) lazily `calloc(1, 4096)`s a block on
//!   first read, stores it in `tl_tcb_ptr`, and returns it as a raw
//!   address; the block is never freed and never `add_region`ed. A
//!   failed `calloc` leaves the slot null, returns 0, and is retried on
//!   the next TPIDR_EL0 read.
//! - MSR (L clear) is ignored entirely — including `MSR TPIDR_EL0, Xt`,
//!   which does *not* update `tl_tcb_ptr`. MRS to X31 still allocates
//!   the TCB but discards the value (`set_reg` with `use_sp = 0`).
//! - No flags are touched by any of this.
//!
//! Integration TODOs:
//! - Merge the locally defined `Cpu`, `CPU`, `TL_TCB_PTR`, `set_reg` and
//!   the `extern "C"` block with the shared definitions of slices 01/09
//!   (slice 09 already contains this same MRS logic); this file is
//!   intentionally self-contained until then.
//! - `in_regions` stays C-owned (`memory.c`) for now; wire the extern
//!   decl to the memory slice when it lands. Note the inherited race:
//!   C's `in_regions` reads `g_regions`/`g_nregions` without taking
//!   `g_regions_lock` (the lock exists but is never taken there);
//!   hardening that is a separate slice, not this one.
//! - `tl_tcb_ptr` storage: C has `_Thread_local unsigned char *` defined
//!   in `hostcall.c:30`. This slice mirrors it with a Rust
//!   `thread_local!` `Cell`; at integration the two must be unified (or
//!   synced) so every slice sees the same TCB pointer per thread.
//! - Call `try_handle_mrs_msr_sys` from `run_interp` at the C position
//!   (interp.c:113-120): after the HINT/barrier block at :111 (whose
//!   encodings are a subset of the MRS class mask) and before SVC at
//!   :122. `true` maps to C's `continue` with `cpu.pc = next` already set.
//! - Not ported (absent in C): guest `MSR TPIDR_EL0` round-trip, a
//!   per-thread `cpu.tpidr` field, page-aligned/region-registered TCB.
//!   In C the TCB is a plain 4096-byte `calloc` block dereferenced by
//!   guest code through the unvalidated `rd_mem`/`wr_mem` slow path.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// `memory.c:125` — "is `[addr, addr+size)` inside one guest region?"
    /// (C `_Bool` return; Rust `bool` has the same 1-byte repr here, as in
    /// slice 01). Reads the region registry lock-free in C; see TODOs.
    fn in_regions(addr: u64, size: u64) -> bool;
    /// libc `calloc(nmemb, size)` -> `void *` (null on failure).
    fn calloc(count: usize, size: usize) -> *mut c_void;
}

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (`V` renamed `v_overflow`, the C `v[32][2]` renamed `simd`).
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
    pub v_overflow: bool,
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
            v_overflow: false,
            simd: [[0; 2]; 32],
        }
    }

    /// Port of `set_reg` (`interp.c:6`), the form MRS uses and the general
    /// helper: register 31 goes to SP when `use_sp`, otherwise the write
    /// is discarded (the TCB is still allocated for `MRS X31, TPIDR_EL0`,
    /// as in C). With `sf == false` only the low 32 bits are stored,
    /// zero-extended. Callers pass `r` in `0..=31` (`insn & 31`).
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
    /// Mirrors `_Thread_local unsigned char *tl_tcb_ptr = NULL`
    /// (`tl.h:63`, defined `hostcall.c:30`): lazily allocated, never freed.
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

// ---------------------------------------------------------------------------
// PAC stripping (memory.c:181, tl.h:56-58)
// ---------------------------------------------------------------------------

/// `0x0000FFFFFFFFFFFF`: the low 48 bits kept by `strip_pac_impl`; the top
/// 16 bits are where arm64e carries the PAC/tag that is being stripped.
pub const PAC_STRIP_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// Probe size passed to `in_regions`: 1 byte, as in C.
pub const PAC_PROBE_SIZE: u64 = 1;

/// The masked candidate `strip_pac_impl` tests: `a & 0x0000FFFFFFFFFFFF`.
pub const fn pac_masked(a: u64) -> u64 {
    a & PAC_STRIP_MASK
}

/// Core of `strip_pac_impl`, with the region predicate as a parameter so
/// the masking decision can be exercised without the C registry:
/// `in_regions(b, 1) ? b : a`. The predicate is consulted exactly once,
/// on the masked candidate with size 1.
pub fn strip_pac_with(a: u64, in_regions: impl FnOnce(u64, u64) -> bool) -> u64 {
    let b = pac_masked(a);
    if in_regions(b, PAC_PROBE_SIZE) {
        b
    } else {
        a
    }
}

/// Port of `strip_pac_impl` (`memory.c:181`): strip the top 16 bits only
/// when the masked value lies in a guest region; otherwise return `a`
/// unchanged, PAC/tag bits included.
pub fn strip_pac_impl(a: u64) -> u64 {
    strip_pac_with(a, |addr, size| {
        // SAFETY: `in_regions` is the C region query (`memory.c:125`);
        // calling it with these plain integers has no memory effects in
        // Rust's model beyond the C registry read it performs.
        unsafe { in_regions(addr, size) }
    })
}

/// Port of the `tl.h:58` inline: `strip_pac` forwards to `strip_pac_impl`.
/// Branch/return sites in interp.c/hostcall.c call this name in C.
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    strip_pac_impl(a)
}

// ---------------------------------------------------------------------------
// MRS/MSR/SYS decode, TPIDR_EL0 TCB (interp.c:112-120)
// ---------------------------------------------------------------------------

/// Class mask `(insn & 0xFFC00000) == 0xD5000000` (MRS/MSR/SYS/SYSL/MSR-imm).
pub const MRS_MSR_SYS_MASK: u32 = 0xFFC0_0000;
pub const MRS_MSR_SYS_BASE: u32 = 0xD500_0000;
/// `MRS Xt, TPIDR_EL0` (`S3_3_C13_C0_2`): Rt (bits 4-0) masked out.
pub const MRS_TPIDR_EL0_MASK: u32 = 0xFFFF_FFE0;
pub const MRS_TPIDR_EL0: u32 = 0xD53B_D040;
/// TCB block size from C's `calloc(1, 4096)`.
pub const TCB_SIZE: usize = 4096;

pub const fn is_mrs_msr_sys(insn: u32) -> bool {
    insn & MRS_MSR_SYS_MASK == MRS_MSR_SYS_BASE
}

/// Bit 21 (`L`): set = MRS (reads a system register), clear = MSR/SYS
/// (ignored here). Meaningful only inside the MRS/MSR/SYS class.
pub const fn is_mrs(insn: u32) -> bool {
    (insn >> 21) & 1 != 0
}

pub const fn is_mrs_tpidr_el0(insn: u32) -> bool {
    insn & MRS_TPIDR_EL0_MASK == MRS_TPIDR_EL0
}

/// Destination/source register field, bits 4-0.
pub const fn mrs_rt(insn: u32) -> u32 {
    insn & 31
}

/// Lazily allocate the TCB exactly as C does: if the slot is null,
/// `calloc(1, 4096)` (zeroed; null on failure, leaving the slot null so
/// the next read retries). Returns the slot as a guest-visible integer
/// address — 0 when allocation failed, as in C.
pub fn tcb_ptr_or_alloc(tl_tcb_ptr: &mut *mut u8) -> u64 {
    if tl_tcb_ptr.is_null() {
        // SAFETY: constant arguments, as in C; the result is a valid
        // 4096-byte zeroed allocation or null on failure.
        *tl_tcb_ptr = unsafe { calloc(1, TCB_SIZE) } as *mut u8;
    }
    *tl_tcb_ptr as usize as u64
}

/// Value an MRS would write: the TCB pointer for TPIDR_EL0, 0 for every
/// other system register. Precondition (as at the C call site): `insn`
/// is in the MRS/MSR/SYS class with L set.
pub fn mrs_read_value(insn: u32, tl_tcb_ptr: &mut *mut u8) -> u64 {
    if is_mrs_tpidr_el0(insn) {
        tcb_ptr_or_alloc(tl_tcb_ptr)
    } else {
        0
    }
}

/// The `interp.c:113-120` block: MRS writes `set_reg(Rt, 1, 0, val)`
/// (64-bit, no SP — Xt31 discards the value), MSR writes nothing, and
/// `pc` advances to `next_pc` either way. TPIDR_EL0 is the only MRS
/// with a non-zero value side effect; flags are untouched.
/// Precondition: `is_mrs_msr_sys(insn)`.
pub fn handle_mrs_msr_sys(cpu: &mut Cpu, tl_tcb_ptr: &mut *mut u8, insn: u32, next_pc: u64) {
    if is_mrs(insn) {
        let val = mrs_read_value(insn, tl_tcb_ptr);
        cpu.set_reg(mrs_rt(insn), true, false, val);
    }
    cpu.pc = next_pc;
}

/// Dispatch form for the interpreter loop: returns `true` (already
/// advanced, C's `continue`) iff `insn` is in the MRS/MSR/SYS class.
/// Must be tried after the HINT/barrier block (`interp.c:111`), whose
/// encodings also match this class mask — see TODOs.
pub fn try_handle_mrs_msr_sys(
    cpu: &mut Cpu,
    tl_tcb_ptr: &mut *mut u8,
    insn: u32,
    next_pc: u64,
) -> bool {
    if !is_mrs_msr_sys(insn) {
        return false;
    }
    handle_mrs_msr_sys(cpu, tl_tcb_ptr, insn, next_pc);
    true
}

/// `handle_mrs_msr_sys` against this thread's mirrored `CPU`/`TL_TCB_PTR`
/// (the C globals `cpu`/`tl_tcb_ptr`).
pub fn try_handle_mrs_msr_sys_current(insn: u32, next_pc: u64) -> bool {
    CPU.with(|cpu| {
        TL_TCB_PTR.with(|tcb| {
            let mut tcb_ptr = tcb.get();
            let handled =
                try_handle_mrs_msr_sys(&mut cpu.borrow_mut(), &mut tcb_ptr, insn, next_pc);
            tcb.set(tcb_ptr);
            handled
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pac_mask_keeps_low_48_bits() {
        assert_eq!(pac_masked(0xFFFF_0000_0000_1234), 0x0000_0000_0000_1234);
        assert_eq!(pac_masked(0x0000_FFFF_FFFF_FFFF), 0x0000_FFFF_FFFF_FFFF);
        assert_eq!(pac_masked(0), 0);
    }

    #[test]
    fn strip_only_when_masked_value_in_regions() {
        let tagged = 0xABCD_0000_0000_1000u64;
        // Masked value in regions: PAC stripped.
        assert_eq!(
            strip_pac_with(tagged, |addr, size| {
                assert_eq!((addr, size), (0x1000, 1));
                true
            }),
            0x1000
        );
        // Masked value not in regions: original returned untouched.
        assert_eq!(strip_pac_with(tagged, |_, _| false), tagged);
        // Already-stripped pointer: both branches agree either way.
        assert_eq!(strip_pac_with(0x1000, |_, _| true), 0x1000);
        assert_eq!(strip_pac_with(0x1000, |_, _| false), 0x1000);
    }

    #[test]
    fn tpidr_el0_decode_masks_out_rt() {
        assert!(is_mrs_msr_sys(0xD53B_D040));
        assert!(is_mrs(0xD53B_D040));
        assert!(is_mrs_tpidr_el0(0xD53B_D040 | 8));
        assert!(is_mrs_tpidr_el0(0xD53B_D040 | 31));
        // TPIDRRO_EL0 (op2=3) and TPIDR_EL1 differ in the encoding: not EL0.
        assert!(!is_mrs_tpidr_el0(0xD53B_D060));
        assert!(!is_mrs_tpidr_el0(0xD538_D080));
        // Same register, MSR direction (L clear).
        assert!(!is_mrs(0xD51B_D040));
    }

    #[test]
    fn mrs_other_registers_read_zero_without_allocating() {
        let mut tcb: *mut u8 = ptr::null_mut();
        assert_eq!(mrs_read_value(0xD53B_0000 | 3, &mut tcb), 0);
        assert!(tcb.is_null());
    }

    #[test]
    fn tcb_alloc_is_lazy_stable_and_never_reallocates() {
        let mut tcb: *mut u8 = ptr::null_mut();
        let first = tcb_ptr_or_alloc(&mut tcb);
        assert_ne!(first, 0);
        assert_eq!(first, tcb as usize as u64);
        // C leaks the block; a second read reuses the same pointer.
        assert_eq!(tcb_ptr_or_alloc(&mut tcb), first);
    }

    #[test]
    fn mrs_tpidr_writes_register_but_xzr_discards_it() {
        let mut cpu = Cpu::new();
        let mut tcb: *mut u8 = ptr::null_mut();
        pc_advance(&mut cpu, &mut tcb, 0xD53B_D040 | 8);
        assert_eq!(cpu.pc, 0x1004);
        assert_eq!(cpu.x[8], tcb as usize as u64);
        assert_ne!(cpu.x[8], 0);
        // MRS X31, TPIDR_EL0: allocates (already done) but writes nowhere.
        let before = cpu.x;
        pc_advance(&mut cpu, &mut tcb, 0xD53B_D040 | 31);
        assert_eq!(cpu.x, before);
        assert_eq!(cpu.sp, 0);
    }

    #[test]
    fn msr_is_ignored_including_tpidr_el0() {
        let mut cpu = Cpu::new();
        cpu.x[9] = 0xDEAD;
        let mut tcb: *mut u8 = ptr::null_mut();
        pc_advance(&mut cpu, &mut tcb, 0xD51B_D040 | 9); // MSR TPIDR_EL0, X9
        assert_eq!(cpu.pc, 0x1004);
        assert_eq!(cpu.x[9], 0xDEAD);
        assert!(tcb.is_null(), "MSR must not allocate or install a TCB");
    }

    fn pc_advance(cpu: &mut Cpu, tcb: &mut *mut u8, insn: u32) {
        cpu.pc = 0x1000;
        assert!(try_handle_mrs_msr_sys(cpu, tcb, insn, 0x1004));
    }
}
