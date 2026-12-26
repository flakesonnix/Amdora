//! Slice 52 — guest memory access: `rd_mem` / `wr_mem`.
//!
//! C sources ported:
//! - `src/memory.c:153-163` — `rd_mem`: in-region fast path is a bare
//!   `memcpy` into a zeroed `uint64_t`; out-of-region falls through to a
//!   `sigsetjmp(g_fault_jb, 1)`-guarded `memcpy` with `g_fault_armed`
//!   set around the copy, printing the fault diagnostic and `exit(139)`
//!   on a fault. Comment in C: `size 1,2,4,8`.
//! - `src/memory.c:165,167-177` — `g_store_gen` and `wr_mem`: the store
//!   generation is bumped with `__atomic_fetch_add(..., __ATOMIC_RELAXED)`
//!   *first*, before the region check and before any copy (fast or
//!   guarded), then the same fast/guarded copy pattern as `rd_mem`.
//! - `src/memory.c:11-21` — the fault machinery the guarded path depends
//!   on: `_Thread_local sigjmp_buf g_fault_jb`, `volatile sig_atomic_t
//!   g_fault_armed`, `g_fault_addr`, and `fault_handler` (armed ->
//!   record `si_addr`, `siglongjmp`; disarmed -> `_exit(128 + sig)`).
//! - `src/memory.c:151` — `_Thread_local uint64_t g_cur_pc`, read only
//!   for the fault diagnostic (written by `interp.c:105` before fetch).
//! - `src/memory.c:125-145` — `in_regions`, referenced only, called as
//!   an `extern "C"` function exactly as C's `rd_mem`/`wr_mem` call it
//!   (it answers "is `[addr, addr+size)` inside one guest region").
//! - `src/tl.h:40-44,53-55` — declarations of the above globals and of
//!   `rd_mem`/`wr_mem`; `src/tl.h:45-49` region types (slice 56 owns).
//!
//! Call-site context (not ported, sizes verified): every C caller of
//! `rd_mem`/`wr_mem` passes 1, 2, 4 or 8 — instruction fetch 4
//! (`interp.c:106`), load/store literal 4/8 (`interp.c:771-773`), GP
//! pair 4/8 via two calls (`interp.c:756,760`), GP single and loader /
//! hostcall accesses 1/4/8. No caller passes 16 to `rd_mem`/`wr_mem`:
//! 16-byte SIMD transfers (`interp.c:783,795-802`) use their own
//! `buf[16]` guarded `memcpy`, bypassing `in_regions` and (on the store
//! side) the `g_store_gen` bump entirely. See TODO 2.
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - Fast path first and unguarded: when `in_regions(addr, size)` holds
//!   the copy is a bare `memcpy` — no `sigsetjmp`, `g_fault_armed` never
//!   touched. A registered-but-unmapped range therefore faults into
//!   `fault_handler` *disarmed* and `_exit(128 + sig)`s with no
//!   diagnostic, exactly as in C.
//! - Slow path order is `sigsetjmp` -> arm -> copy -> disarm, with the
//!   jump buffer established *before* arming. On a fault the handler
//!   records `si_addr` in `g_fault_addr` and `siglongjmp`s with the
//!   signal number as the value, so `sigsetjmp` returns non-zero and
//!   the C diagnostic (`reading`/`writing %#llx at pc=%#llx`, fault
//!   address + `g_cur_pc`) prints before `exit(139)` — literal 139 for
//!   either signal, not `128 + sig` (that formula is only the disarmed
//!   handler's `_exit`).
//! - `wr_mem` bumps `g_store_gen` (`RELAXED` fetch-add of 1, old value
//!   discarded) unconditionally at entry: before the region check, on
//!   both paths, and even when the store then faults (unobservable only
//!   because the fault path exits). `rd_mem` never bumps. The bump is
//!   what invalidates the interpreter's TLS reservation cache
//!   (`interp.c:857-864`: cached `(addr, gen)` must still match).
//! - Copies are exactly `size` bytes (`memcpy` length, and `(uint64_t)
//!   size` to `in_regions`): partial reads zero-extend from the
//!   zero-initialised `v`, partial writes touch only the low `size`
//!   bytes, and an unaligned address at a page end faults at the same
//!   byte C would. Staging is a native-endian copy into/out of the
//!   `u64` storage, i.e. bit-identical to C `memcpy` on any host (the
//!   tl host is little-endian arm64, so this also matches slice 20's
//!   `to_le_bytes` helpers there).
//! - One-deep only: a single TLS jump buffer per thread, as in C. The
//!   armed flag is set only around the guarded copy itself.
//!
//! Deviations (each also marked `DEVIATION` in code; all confined to
//! inputs that are undefined behaviour in C):
//! - D1 size 16 (and 9..=15): C `rd_mem`/`wr_mem` with `size > 8` would
//!   `memcpy` past the 8-byte `v` (stack smash on read, read-past-
//!   local on write). No caller does this. Here sizes 9..=16 stage
//!   through a zeroed 16-byte buffer: reads return the low 64 bits
//!   (bytes 0..8, the value C's `v` would have held), writes store the
//!   value's bytes zero-extended. Real 128-bit transfers go through
//!   `rd_mem128` / `wr_mem128` / the byte helpers below.
//! - D2 out-of-contract sizes: `size < 0` or `size > 16` panics. In C
//!   these reach `memcpy` with a huge length (after `(uint64_t)size`
//!   makes `in_regions` fail) and fault to exit 139, or smash `v` —
//!   undefined either way; the panic states the contract instead.
//!   In `wr_mem` the generation bump has already happened, as in C.
//! - D3 exit flushing: C `fprintf(stderr, ...)` + `exit(139)`; Rust
//!   prints with `eprintln!`, flushes both streams explicitly (as
//!   slice 56's fatal helper does), then `process::exit(139)`. The
//!   diagnostic text is byte-identical (`%#llx`: `0` for zero, else
//!   `0x...`, via `c_hex`).
//! - D4 `fault_handler` null-`siginfo` guard: C dereferences
//!   `info->si_addr` unconditionally. `SA_SIGINFO` guarantees a valid
//!   `siginfo_t*`, so the guard (fault address 0) is unreachable in
//!   practice and only avoids UB on a contract violation.
//!
//! Storage note: C's fault state is `_Thread_local` C globals
//! (`memory.c:11-13,151`); this slice mirrors them with Rust
//! `thread_local!` (the slice 20/54 pattern) and owns the canonical
//! `fault_handler` / `rd_mem` / `wr_mem` symbols. `g_store_gen` moves
//! to a Rust `AtomicU64` exported under the exact C symbol name.
//!
//! Integration TODOs:
//! 1. Cut over atomically: delete C's `rd_mem`/`wr_mem`/`g_store_gen`
//!    (`memory.c:153-177`), `fault_handler` + its TLS (`memory.c:11-21`)
//!    and `g_cur_pc` (`memory.c:151`) definitions when this slice lands;
//!    do not link both. Slice 01's `extern` decls of `fault_handler` /
//!    `rd_mem` then resolve here. Drop slice 20's mirrored
//!    `neon_ldst_pair_fault_handler` and its local TLS copies — one
//!    handler and one jump buffer per thread must serve every site.
//! 2. Inline guarded-copy sites that share `g_fault_jb` today must be
//!    unified onto this state (or they break): SIMD single ld/st
//!    (`interp.c:797-802`, always guarded — no `in_regions` fast path,
//!    store does *not* bump `g_store_gen`), exclusive-store fast path
//!    (`interp.c:863-864`, manual bump only when the reservation
//!    succeeds), and the recoverable hostcall readers
//!    (`hostcall.c:159-160,743-744`, `sigsetjmp` -> `return 0` instead
//!    of exit 139 — needs a recoverable variant if adopted).
//!    `guest_read_bytes` / `guest_write_bytes` below are the no-bump
//!    cores for the SIMD sites; adopting them adds the fast path (and
//!    changes the fault path for registered-but-unmapped ranges), so
//!    confirm per site, as flagged in slice 20.
//! 3. `g_store_gen` readers/writers outside this slice: the TLS cache
//!    load (`interp.c:858` `__ATOMIC_RELAXED` load -> `store_gen()`),
//!    its plain (non-atomic) compare (`interp.c:862` — audit, make it
//!    an atomic load), manual bumps (`interp.c:864,886,967` ->
//!    `bump_store_gen()`), and SIMD pair/single stores that bump
//!    nothing today (`interp.c:740,802` — preserve, or fix the TLS
//!    staleness hazard deliberately; do not drift accidentally).
//! 4. `in_regions` stays C-owned (slice 56); note C searches it
//!    unlocked, so this slice inherits that race on both paths until
//!    slice 56's locking version lands (its D5 deadlock audit covers
//!    these callers). The call sites here do not change either way.
//! 5. `SigJmpBuf` is over-allocated (32 x u64 = 256 bytes) for Darwin
//!    arm64 `sigjmp_buf` (196 bytes) and `SigInfo.si_addr` sits at
//!    offset 24 per Darwin `__siginfo` (both as in slice 20). Verify
//!    on any other platform before trusting the guarded path there.
//!    Locals live across `sigsetjmp` are never modified between the
//!    `sigsetjmp` and the copy (only the TLS armed flag is), mirroring
//!    C's reliance on its volatile TLS globals there.
//! 6. Fault-path gates run at integration in a subprocess (in-process
//!    tests cannot: the path `exit(139)`s): bad-address read/write
//!    diagnostic text + code 139, disarmed-fault `_exit(128 + sig)`,
//!    and a registered-region store bumping the generation exactly
//!    once (including on the slow path).

use std::cell::{Cell, UnsafeCell};
use std::ffi::{c_int, c_void};
use std::io::Write as _;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

// ---------------------------------------------------------------------------
// Constants (memory.c:159,173 exit code; tl.h sizes)
// ---------------------------------------------------------------------------

/// C guarded-access fault exit: literal `exit(139)` in both `rd_mem`
/// and `wr_mem` (128 + SIGSEGV), regardless of the actual signal.
pub const FAULT_EXIT_CODE: c_int = 139;

/// Largest transfer the staging buffers hold: sizes 1/2/4/8 live in a
/// `u64`; 9..=16 stage through 16 bytes (DEVIATION D1).
pub const MAX_ACCESS_SIZE: usize = 16;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// Opaque `sigjmp_buf` storage. Over-allocated for Darwin arm64
/// (`int[49]` = 196 bytes); see TODO 5.
#[repr(C, align(8))]
pub struct SigJmpBuf {
    words: [u64; 32],
}

impl SigJmpBuf {
    const fn zeroed() -> Self {
        SigJmpBuf { words: [0; 32] }
    }
}

/// Darwin `struct __siginfo` prefix (sys/signal.h): `si_addr` at byte
/// offset 24, after signo/errno/code/pid/uid/status (as in slice 20).
#[repr(C)]
pub struct SigInfo {
    pub si_signo: c_int,
    pub si_errno: c_int,
    pub si_code: c_int,
    pub si_pid: c_int,
    pub si_uid: u32,
    pub si_status: c_int,
    pub si_addr: *mut c_void,
}

extern "C" {
    /// `memory.c:125` — "is `[addr, addr+size)` inside one guest
    /// region?" (slice 56 owns the registry; C reads it unlocked).
    fn in_regions(addr: u64, size: u64) -> bool;
    /// libc `sigsetjmp` with signal-mask save (`savemask` = 1, as in C).
    fn sigsetjmp(env: *mut SigJmpBuf, savemask: c_int) -> c_int;
    /// libc `siglongjmp`; never returns.
    fn siglongjmp(env: *mut SigJmpBuf, val: c_int) -> !;
    /// libc `_exit`; never returns (disarmed-fault path in the handler).
    fn _exit(status: c_int) -> !;
}

// ---------------------------------------------------------------------------
// Fault state (memory.c:11-13,151), mirrored as Rust TLS (see TODO 1)
// ---------------------------------------------------------------------------

thread_local! {
    /// Mirrors C `g_fault_jb` (`memory.c:11`): the one jump buffer the
    /// guarded copies establish with `sigsetjmp`.
    pub static FAULT_JB: UnsafeCell<SigJmpBuf> = UnsafeCell::new(SigJmpBuf::zeroed());
    /// Mirrors C `g_fault_armed` (`memory.c:11`, `volatile sig_atomic_t`):
    /// set only around a guarded copy; only `fault_handler` reads it
    /// asynchronously.
    pub static FAULT_ARMED: crate::glue::VolCell<bool> = crate::glue::VolCell::new(false);
    /// Mirrors C `g_fault_addr` (`memory.c:13`): `si_addr` of the last
    /// armed fault, written by the handler, read by the diagnostic.
    pub static FAULT_ADDR: crate::glue::VolCell<u64> = crate::glue::VolCell::new(0);
    /// Mirrors C `g_cur_pc` (`memory.c:151`): current guest pc for the
    /// fault diagnostic, written by the interpreter before each fetch
    /// (`interp.c:105`).
    pub static CUR_PC: Cell<u64> = Cell::new(0);
}

fn fault_jb() -> *mut SigJmpBuf {
    FAULT_JB.with(|b| b.get())
}

/// Current guest pc for fault diagnostics (C `g_cur_pc`).
pub fn cur_pc() -> u64 {
    CUR_PC.with(|pc| pc.get())
}

/// Set the diagnostic pc (C `g_cur_pc = cpu.pc`, `interp.c:105`).
pub fn set_cur_pc(pc: u64) {
    CUR_PC.with(|p| p.set(pc));
}

/// Faulting guest address recorded by the handler (C `g_fault_addr`).
pub fn fault_addr() -> u64 {
    FAULT_ADDR.with(|a| a.get())
}

/// Port of `fault_handler` (`memory.c:15-21`): if a guarded copy is
/// armed on this thread, record `si_addr` and `siglongjmp` back to the
/// `sigsetjmp` that armed it (the signal number is the jump value);
/// otherwise `_exit(128 + sig)`. Installed for SIGSEGV/SIGBUS with
/// `SA_SIGINFO` by the interpreter entry (slice 01). This slice owns
/// the canonical symbol; slice 20's mirror must be dropped (TODO 1).
#[no_mangle]
pub extern "C" fn fault_handler(sig: c_int, info: *mut SigInfo, _ctx: *mut c_void) {
    if FAULT_ARMED.with(|f| f.get()) {
        // DEVIATION D4: C dereferences `info` unconditionally; a null
        // `siginfo_t*` cannot occur under SA_SIGINFO.
        let addr = if info.is_null() {
            0
        } else {
            // SAFETY: `info` is the `siginfo_t` supplied by the
            // sigaction machinery for this signal.
            unsafe { (*info).si_addr as u64 }
        };
        FAULT_ADDR.with(|a| a.set(addr));
        // SAFETY: the buffer was established by `sigsetjmp` in the
        // guarded copy on this thread, and the armed flag says we are
        // still inside it.
        unsafe { siglongjmp(fault_jb(), sig) }
    }
    // SAFETY: `_exit` never returns.
    unsafe { _exit(128 + sig) }
}

// ---------------------------------------------------------------------------
// Store generation (memory.c:165,169; tl.h:44)
// ---------------------------------------------------------------------------

/// `g_store_gen` (`memory.c:165`): bumped by every `wr_mem` (and by the
/// interpreter's manual atomic-store sites) to invalidate caches keyed
/// on a previously observed generation (the TLS reservation cache,
/// `interp.c:857-864`). Exported under the exact C symbol name so C
/// readers keep working across the cutover; `AtomicU64` has the same
/// size/alignment as the C `uint64_t`. Starts at 0, as in C.
#[export_name = "g_store_gen"]
pub static STORE_GEN: AtomicU64 = AtomicU64::new(0);

/// Current store generation (C `__atomic_load_n(&g_store_gen,
/// __ATOMIC_RELAXED)`, `interp.c:858`).
pub fn store_gen() -> u64 {
    STORE_GEN.load(Ordering::Relaxed)
}

/// Bump the store generation by 1 (C
/// `__atomic_fetch_add(&g_store_gen, 1, __ATOMIC_RELAXED)`), returning
/// the previous value. Wraps modulo 2^64, as C's `uint64_t` does.
pub fn bump_store_gen() -> u64 {
    STORE_GEN.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Fault diagnostic + guarded copy core (memory.c:153-177 pattern)
// ---------------------------------------------------------------------------

/// C `printf("%#llx", v)` rendering: `0x…` lowercase, but plain `0`
/// for zero (the `#` flag adds the prefix only for non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// The `sigsetjmp` landing pad shared by `rd_mem`/`wr_mem`: print the
/// C diagnostic (fault address + `g_cur_pc`) and `exit(139)`. Streams
/// are flushed first (DEVIATION D3); `process::exit` runs no
/// destructors, so the flush must be explicit.
fn fault_exit(writing: bool) -> ! {
    let fault_addr = FAULT_ADDR.with(|a| a.get());
    let pc = CUR_PC.with(|p| p.get());
    eprintln!(
        "tl-run: guest memory fault {} {} at pc={}",
        if writing { "writing" } else { "reading" },
        c_hex(fault_addr),
        c_hex(pc),
    );
    let _ = std::io::stderr().flush();
    let _ = std::io::stdout().flush();
    std::process::exit(FAULT_EXIT_CODE)
}

/// Copy `len` bytes between a live Rust buffer and guest address
/// `addr`, exactly as `rd_mem`/`wr_mem` copy: bare `memcpy` when
/// `pred(addr, len)` holds (the `in_regions` fast path), otherwise
/// `sigsetjmp` -> arm -> copy -> disarm, exiting 139 on a fault.
///
/// `dst`/`src` are the two copy ends (one is the Rust buffer, the
/// other the guest pointer `addr as *mut u8` / `*const u8`); they must
/// be valid for `len` bytes and non-overlapping (the C `memcpy`
/// contract). No local is modified between `sigsetjmp` and the copy
/// except the TLS armed flag, so every captured value survives a
/// `siglongjmp` back, as POSIX requires (TODO 5).
unsafe fn copy_fast_or_guarded(
    dst: *mut u8,
    src: *const u8,
    len: usize,
    addr: u64,
    writing: bool,
    pred: &dyn Fn(u64, u64) -> bool,
) {
    if pred(addr, len as u64) {
        // SAFETY: fast path — the range is inside registered guest
        // regions per the predicate, and the buffer end is valid.
        unsafe { ptr::copy_nonoverlapping(src, dst, len) };
        return;
    }
    let jb = fault_jb();
    // SAFETY: `jb` is this thread's SigJmpBuf; `sigsetjmp` returns 0
    // here or the signal number via `siglongjmp` from the handler.
    let jumped = unsafe { sigsetjmp(jb, 1) };
    if jumped != 0 {
        fault_exit(writing);
    }
    FAULT_ARMED.with(|f| f.set(true));
    // SAFETY: buffer end valid; `addr` is the raw guest pointer, as in C.
    unsafe { ptr::copy_nonoverlapping(src, dst, len) };
    FAULT_ARMED.with(|f| f.set(false));
}

/// Guarded guest read into a slice (any length, including 16), with
/// `pred` standing in for `in_regions`: fast copy when the range is
/// in-region, otherwise the armed `sigsetjmp` copy. Never bumps the
/// store generation. This is the `rd_mem` pattern generalised to a
/// buffer, for callers that stage bytes themselves (slice 20 style).
pub fn guest_read_bytes_with(addr: u64, dst: &mut [u8], pred: impl Fn(u64, u64) -> bool) {
    // SAFETY: `dst` is a live slice; `addr` is the raw guest pointer.
    unsafe {
        copy_fast_or_guarded(
            dst.as_mut_ptr(),
            addr as *const u8,
            dst.len(),
            addr,
            false,
            &pred,
        )
    }
}

/// `guest_read_bytes_with` against the C `in_regions` (the form
/// `rd_mem` uses).
pub fn guest_read_bytes(addr: u64, dst: &mut [u8]) {
    guest_read_bytes_with(addr, dst, |a, s| {
        // SAFETY: plain integers, as in C.
        unsafe { in_regions(a, s) }
    })
}

/// Guarded guest write from a slice (any length, including 16), with
/// `pred` standing in for `in_regions`. Never bumps the store
/// generation — that is `wr_mem`'s job, and the C SIMD-single store
/// site (`interp.c:802`) bumps nothing (TODO 2/3). Use `wr_mem` /
/// `wr_mem128` when the bump is wanted.
pub fn guest_write_bytes_with(addr: u64, src: &[u8], pred: impl Fn(u64, u64) -> bool) {
    // SAFETY: `src` is a live slice; `addr` is the raw guest pointer.
    unsafe {
        copy_fast_or_guarded(
            addr as *mut u8,
            src.as_ptr(),
            src.len(),
            addr,
            true,
            &pred,
        )
    }
}

/// `guest_write_bytes_with` against the C `in_regions`.
pub fn guest_write_bytes(addr: u64, src: &[u8]) {
    guest_write_bytes_with(addr, src, |a, s| {
        // SAFETY: plain integers, as in C.
        unsafe { in_regions(a, s) }
    })
}

// ---------------------------------------------------------------------------
// rd_mem (memory.c:153-163)
// ---------------------------------------------------------------------------

/// Port of `rd_mem(addr, size)` (`memory.c:153`) with the region
/// predicate injected: `size` 1/2/4/8 (any `0..=8`) copies exactly
/// `size` bytes into a zeroed `u64` and returns it (zero-extended);
/// 9..=16 stages through a zeroed 16-byte buffer and returns the low
/// 64 bits (DEVIATION D1 — C would smash its 8-byte `v`); other sizes
/// panic (DEVIATION D2). `pred` is consulted exactly once, with
/// `(addr, size as u64)` as in C. Never bumps the store generation.
pub fn rd_mem_with(addr: u64, size: c_int, pred: impl Fn(u64, u64) -> bool) -> u64 {
    let n = size as usize;
    match n {
        0..=8 => {
            let mut v: u64 = 0;
            // SAFETY: `v` staging is valid for `n <= 8` bytes; the
            // guest end is the raw `addr` pointer, as in C.
            unsafe {
                copy_fast_or_guarded(
                    ptr::addr_of_mut!(v).cast::<u8>(),
                    addr as *const u8,
                    n,
                    addr,
                    false,
                    &pred,
                )
            }
            v
        }
        9..=MAX_ACCESS_SIZE => {
            let mut buf = [0u8; MAX_ACCESS_SIZE];
            // SAFETY: `buf` is valid for `n <= 16` bytes.
            unsafe {
                copy_fast_or_guarded(
                    buf.as_mut_ptr(),
                    addr as *const u8,
                    n,
                    addr,
                    false,
                    &pred,
                )
            }
            let mut v: u64 = 0;
            // SAFETY: both buffers are valid for 8 bytes.
            unsafe {
                ptr::copy_nonoverlapping(buf.as_ptr(), ptr::addr_of_mut!(v).cast::<u8>(), 8)
            };
            v
        }
        _ => panic!(
            "rd_mem: size {size} outside the C contract (0..={MAX_ACCESS_SIZE} staged; \
             callers pass 1, 2, 4 or 8)"
        ),
    }
}

/// 16-byte read core with injected predicate (full width, unlike
/// `rd_mem`'s low-64 staging): fast path or armed guarded copy of
/// exactly 16 bytes into a native-endian `u128`. Never bumps.
pub fn rd_mem128_with(addr: u64, pred: impl Fn(u64, u64) -> bool) -> u128 {
    let mut v: u128 = 0;
    // SAFETY: `v` staging is valid for 16 bytes.
    unsafe {
        copy_fast_or_guarded(
            ptr::addr_of_mut!(v).cast::<u8>(),
            addr as *const u8,
            16,
            addr,
            false,
            &pred,
        )
    }
    v
}

/// Full 16-byte read against the C `in_regions` (the SIMD-single load
/// shape, `interp.c:796-798`, plus the fast path).
pub fn rd_mem128(addr: u64) -> u128 {
    rd_mem128_with(addr, |a, s| {
        // SAFETY: plain integers, as in C.
        unsafe { in_regions(a, s) }
    })
}

/// Port of `rd_mem` (`memory.c:153`): C ABI, `size` 1/2/4/8 from every
/// call site. In-region fast path is a bare copy; out-of-region is
/// the armed `sigsetjmp` copy that exits 139 on a fault.
#[no_mangle]
pub extern "C" fn rd_mem(addr: u64, size: c_int) -> u64 {
    rd_mem_with(addr, size, |a, s| {
        // SAFETY: plain integers, as in C.
        unsafe { in_regions(a, s) }
    })
}

// ---------------------------------------------------------------------------
// wr_mem (memory.c:165,167-177)
// ---------------------------------------------------------------------------

/// Port of `wr_mem(addr, v, size)` (`memory.c:167`) with the region
/// predicate injected. Ordering is C's exactly: the `RELAXED`
/// store-generation bump is the first effect — before the predicate
/// (hence before the fast/guarded choice), before the copy, and even
/// before the size-contract panic (DEVIATION D2) — then exactly
/// `size` bytes of `v`'s native representation are stored (1/2/4/8
/// in practice; 9..=16 zero-extended staging, DEVIATION D1).
pub fn wr_mem_with(addr: u64, value: u64, size: c_int, pred: impl Fn(u64, u64) -> bool) {
    // memory.c:169 — bump first, unconditionally, RELAXED.
    let _ = bump_store_gen();
    let n = size as usize;
    match n {
        0..=8 => {
            // SAFETY: `value` staging is valid for `n <= 8` bytes.
            unsafe {
                copy_fast_or_guarded(
                    addr as *mut u8,
                    ptr::addr_of!(value).cast::<u8>(),
                    n,
                    addr,
                    true,
                    &pred,
                )
            }
        }
        9..=MAX_ACCESS_SIZE => {
            let mut buf = [0u8; MAX_ACCESS_SIZE];
            // SAFETY: both buffers valid for 8 bytes; the rest of
            // `buf` stays zero (the C high bytes were adjacent-stack
            // garbage — DEVIATION D1).
            unsafe {
                ptr::copy_nonoverlapping(
                    ptr::addr_of!(value).cast::<u8>(),
                    buf.as_mut_ptr(),
                    8,
                )
            };
            // SAFETY: `buf` is valid for `n <= 16` bytes.
            unsafe {
                copy_fast_or_guarded(addr as *mut u8, buf.as_ptr(), n, addr, true, &pred)
            }
        }
        _ => panic!(
            "wr_mem: size {size} outside the C contract (0..={MAX_ACCESS_SIZE} staged; \
             callers pass 1, 2, 4 or 8)"
        ),
    }
}

/// 16-byte store core with injected predicate: bumps the store
/// generation first (as `wr_mem` does — note the C SIMD-single store
/// site bumps nothing; see TODO 2/3 before adopting this there), then
/// stores exactly 16 native bytes, fast or guarded.
pub fn wr_mem128_with(addr: u64, value: u128, pred: impl Fn(u64, u64) -> bool) {
    let _ = bump_store_gen();
    // SAFETY: `value` staging is valid for 16 bytes.
    unsafe {
        copy_fast_or_guarded(
            addr as *mut u8,
            ptr::addr_of!(value).cast::<u8>(),
            16,
            addr,
            true,
            &pred,
        )
    }
}

/// Full 16-byte store against the C `in_regions`, generation bump
/// included (see `wr_mem128_with`).
pub fn wr_mem128(addr: u64, value: u128) {
    wr_mem128_with(addr, value, |a, s| {
        // SAFETY: plain integers, as in C.
        unsafe { in_regions(a, s) }
    })
}

/// Port of `wr_mem` (`memory.c:167`): C ABI. Bumps `g_store_gen`
/// (`RELAXED`) before anything else, then bare-copies in-region or
/// takes the armed `sigsetjmp` path (exit 139 on a fault).
#[no_mangle]
pub extern "C" fn wr_mem(addr: u64, value: u64, size: c_int) {
    wr_mem_with(addr, value, size, |a, s| {
        // SAFETY: plain integers, as in C.
        unsafe { in_regions(a, s) }
    })
}

// ---------------------------------------------------------------------------
// Tests. The predicate-injected `_with` cores are what they exercise;
// the fault-exit paths are not (they would exit the test runner —
// integration gates, TODO 6).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Test-only slow-path stub for the C-owned `in_regions`: defined
    /// in this submodule (no namespace clash with the root extern
    /// decl) purely so a standalone `rustc --test` link resolves.
    /// Never compiled into a library build.
    #[no_mangle]
    pub extern "C" fn in_regions(_addr: u64, _size: u64) -> bool {
        false
    }

    /// Native-endian load of `bytes` (1..=8) into a zeroed `u64` —
    /// the test-side mirror of the implementation's staging copy.
    fn native_u64(bytes: &[u8]) -> u64 {
        assert!(bytes.len() <= 8);
        let mut v: u64 = 0;
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), ptr::addr_of_mut!(v).cast::<u8>(), bytes.len())
        };
        v
    }

    fn native_u128(bytes: &[u8]) -> u128 {
        assert!(bytes.len() <= 16);
        let mut v: u128 = 0;
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), ptr::addr_of_mut!(v).cast::<u8>(), bytes.len())
        };
        v
    }

    const DATA: [u8; 16] = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
        0x00,
    ];

    #[test]
    fn rd_mem_sizes_zero_extend_on_both_paths() {
        // Unaligned (offset 1) stack buffer as the "guest" range:
        // memcpy semantics must not require alignment, as in C.
        let mut backing = [0xEEu8; 24];
        backing[1..17].copy_from_slice(&DATA);
        let base = unsafe { backing.as_ptr().add(1) } as u64;
        for fast in [true, false] {
            for size in [1i32, 2, 4, 8] {
                let pred = |a: u64, s: u64| {
                    assert_eq!(a, base);
                    assert_eq!(s, size as u64);
                    fast
                };
                let got = rd_mem_with(base, size, pred);
                assert_eq!(got, native_u64(&DATA[..size as usize]), "size {size} fast={fast}");
                // Guarded path disarms after a successful copy.
                assert!(!FAULT_ARMED.with(|f| f.get()));
            }
            // Size 0 copies nothing and returns the zeroed `v`.
            assert_eq!(rd_mem_with(base, 0, |_, _| fast), 0);
        }
    }

    #[test]
    fn rd_mem_16_returns_low_64_and_rd_mem128_returns_all() {
        let mut backing = [0xEEu8; 16];
        backing.copy_from_slice(&DATA);
        let base = backing.as_ptr() as u64;
        assert_eq!(rd_mem_with(base, 16, |_, _| true), native_u64(&DATA[..8]));
        assert_eq!(rd_mem_with(base, 16, |_, _| false), native_u64(&DATA[..8]));
        assert_eq!(rd_mem128_with(base, |_, _| true), native_u128(&DATA));
        assert_eq!(rd_mem128_with(base, |_, _| false), native_u128(&DATA));
    }

    #[test]
    fn guest_byte_helpers_copy_exact_lengths_without_bumping() {
        let mut src = [0xEEu8; 20];
        src[2..18].copy_from_slice(&DATA);
        let saddr = unsafe { src.as_ptr().add(2) } as u64;
        for fast in [true, false] {
            let mut dst = [0u8; 16];
            guest_read_bytes_with(saddr, &mut dst, |_, _| fast);
            assert_eq!(dst, DATA);
            let mut back = [0xAAu8; 20];
            let daddr = unsafe { back.as_mut_ptr().add(2) } as u64;
            guest_write_bytes_with(daddr, &DATA, |_, _| fast);
            assert_eq!(&back[2..18], &DATA);
            assert_eq!(back[0], 0xAA);
            assert_eq!(back[19], 0xAA);
        }
        // The public (extern-predicate) forms also work over a live
        // buffer: whichever path the registry picks, bytes are exact.
        let mut dst = [0u8; 16];
        guest_read_bytes(backing_addr(&DATA), &mut dst);
        assert_eq!(dst, DATA);
    }

    fn backing_addr(data: &[u8; 16]) -> u64 {
        data.as_ptr() as u64
    }

    /// All store-generation assertions live in this one test: tests
    /// run in parallel, and every other test is read-only or uses the
    /// no-bump byte helpers, so the counter moves only here.
    #[test]
    fn wr_mem_bumps_generation_first_then_copies_each_size() {
        let value: u64 = 0xAABB_CCDD_EEFF_0011;
        let vbytes = value.to_ne_bytes();
        let before = store_gen();

        // Reads never bump.
        let data_addr = DATA.as_ptr() as u64;
        let _ = rd_mem_with(data_addr, 8, |_, _| true);
        let _ = rd_mem128_with(data_addr, |_, _| true);
        assert_eq!(store_gen(), before);

        // The byte helpers never bump either.
        let mut scratch = [0u8; 16];
        guest_write_bytes_with(scratch.as_mut_ptr() as u64, &DATA, |_, _| true);
        guest_read_bytes_with(data_addr, &mut scratch, |_, _| true);
        assert_eq!(store_gen(), before);

        // Each wr_mem: generation already bumped when the predicate
        // is consulted (bump is the first effect), +1 per call.
        let expected = Cell::new(before);
        let mut call = 0u64;
        for fast in [true, false] {
            for size in [1i32, 2, 4, 8, 16] {
                let mut buf = [0x77u8; 24];
                let addr = unsafe { buf.as_mut_ptr().add(3) } as u64;
                let exp = &expected;
                wr_mem_with(addr, value, size, |a, s| {
                    assert_eq!(store_gen(), exp.get() + 1, "bump precedes pred (call {call})");
                    assert_eq!((a, s), (addr, size as u64));
                    fast
                });
                expected.set(expected.get() + 1);
                call += 1;
                let n = size as usize;
                assert_eq!(&buf[3..3 + n.min(8)], &vbytes[..n.min(8)], "size {size}");
                if n > 8 {
                    assert!(buf[3 + 8..3 + n].iter().all(|&b| b == 0), "size {size} pad");
                }
                // Bytes outside the transfer are untouched.
                assert!(buf[..3].iter().all(|&b| b == 0x77));
                assert!(buf[3 + n..].iter().all(|&b| b == 0x77));
            }
        }
        // wr_mem128 bumps first too, and stores all 16 bytes.
        let v128: u128 = 0x0011_2233_4455_6677_8899_AABB_CCDD_EEFF;
        let mut buf = [0x55u8; 16];
        wr_mem128_with(buf.as_mut_ptr() as u64, v128, |_, _| {
            assert_eq!(store_gen(), expected.get() + 1);
            false
        });
        expected.set(expected.get() + 1);
        assert_eq!(buf, v128.to_ne_bytes());
        assert_eq!(store_gen(), expected.get());
        assert_eq!(call, 10);
    }

    #[test]
    #[should_panic(expected = "outside the C contract")]
    fn rd_mem_rejects_out_of_contract_sizes() {
        let _ = rd_mem_with(DATA.as_ptr() as u64, 17, |_, _| true);
    }

    #[test]
    #[should_panic(expected = "outside the C contract")]
    fn rd_mem_rejects_negative_size() {
        let _ = rd_mem_with(DATA.as_ptr() as u64, -1, |_, _| true);
    }

    #[test]
    fn cur_pc_and_fault_addr_tls_roundtrip() {
        set_cur_pc(0x1000);
        assert_eq!(cur_pc(), 0x1000);
        FAULT_ADDR.with(|a| a.set(0xDEAD));
        assert_eq!(fault_addr(), 0xDEAD);
        FAULT_ADDR.with(|a| a.set(0));
    }

    #[test]
    fn c_hex_matches_printf_hash_llx() {
        assert_eq!(c_hex(0), "0");
        assert_eq!(c_hex(0x1000), "0x1000");
        assert_eq!(c_hex(0xDEAD_BEEF), "0xdeadbeef");
    }
}
