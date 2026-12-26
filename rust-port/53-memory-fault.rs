//! Slice 53 — guest fault recovery: the `SIGSEGV`/`SIGBUS` handler, its
//! per-thread jump buffer / armed flag / fault address, the `sigaction`
//! install at `run_interp` entry, and `guest_stack_slot`'s guarded read.
//!
//! C sources ported:
//! - `src/memory.c:11-21`:
//!   ```c
//!   _Thread_local sigjmp_buf g_fault_jb;
//!   _Thread_local volatile sig_atomic_t g_fault_armed = 0;
//!   _Thread_local uint64_t g_fault_addr = 0;
//!   void fault_handler(int sig, siginfo_t *info, void *ctx) {
//!       (void)ctx;
//!       if (g_fault_armed) {
//!           g_fault_addr = (uint64_t)info->si_addr;
//!           siglongjmp(g_fault_jb, sig);
//!       }
//!       _exit(128 + sig);
//!   }
//!   ```
//! - `src/tl.h:40-43,50` — the `_Thread_local` externs for `g_fault_jb`,
//!   `g_fault_armed`, `g_fault_addr` (and adjacent `g_cur_pc`, used only by
//!   the other guarded sites' diagnostics; not ported here) plus the
//!   `fault_handler` declaration.
//! - `src/interp.c:69-72` — the install at the head of `run_interp`:
//!   ```c
//!   struct sigaction sa; memset(&sa, 0, sizeof(sa));
//!   sa.sa_sigaction = fault_handler;
//!   sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
//!   sigaction(SIGSEGV, &sa, NULL); sigaction(SIGBUS, &sa, NULL);
//!   ```
//!   Only the install is ported (`install_fault_handlers`); the loop body
//!   is slice 01. It runs on *every* `run_interp` entry in C and overwrites
//!   any previous `SIGSEGV`/`SIGBUS` disposition (old action discarded via
//!   NULL `oact`, both return values ignored).
//! - `src/hostcall.c:155-162` — `guest_stack_slot`, the guarded read:
//!   ```c
//!   static uint64_t guest_stack_slot(uint64_t sp, int idx) {
//!       uint64_t a = sp + (uint64_t)idx * 8;
//!       if (!in_regions(a, 8)) return 0;
//!       uint64_t v = 0;
//!       if (sigsetjmp(g_fault_jb, 1)) return 0;
//!       g_fault_armed = 1; memcpy(&v, (void *)(uintptr_t)a, 8);
//!       g_fault_armed = 0;
//!       return v;
//!   }
//!   ```
//!   Called only from the variadic/struct host-call marshalling in
//!   `hostcall.c` (e.g. `:200-210`, `:2179-2186`); those callers are not
//!   ported here.
//!
//! Context referenced, not ported: the other guarded copies share this
//! exact TLS + handler and re-`sigsetjmp` per access — `rd_mem`/`wr_mem`
//! (`memory.c:159-175`, fast path through `in_regions`, fault exits 139
//! with a `reading`/`writing … at pc=%#llx` line), the SIMD single
//! load/store (`interp.c:797-802`, armed unconditionally, exit 139), and
//! the exclusive-store path (`interp.c:863`, exit 139 after unlocking).
//! `in_regions` (`memory.c:125-145`, slice 56) stays an `extern "C"` call.
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - The handler ignores `ctx`. If armed, it records `info->si_addr` in
//!   `g_fault_addr` and `siglongjmp`s to this thread's `g_fault_jb` with
//!   val == the signal number itself (10/11, so the pad's `sigsetjmp`
//!   returns nonzero). If val were 0, POSIX makes `sigsetjmp` return 1;
//!   unreachable for the two installed signals. If not armed, it calls
//!   `_exit(128 + sig)` (139 for `SIGSEGV`, 138 for `SIGBUS`) with no
//!   diagnostic and never returns.
//! - `sigsetjmp(env, 1)` everywhere: the signal mask is saved at the pad
//!   and restored by `siglongjmp`.
//! - Install zeroes the `sigaction` (mask = 0), sets only the handler and
//!   `SA_SIGINFO | SA_ONSTACK`, installs for both signals unconditionally,
//!   and ignores both results. No `SA_RESTART`, no `sigaltstack` anywhere
//!   in C, so `SA_ONSTACK` is inert today: the handler runs on the
//!   interrupted stack.
//! - `guest_stack_slot`: address arithmetic wraps exactly like C unsigned
//!   math (`sp + (uint64_t)idx * 8`, negative `idx` sign-extends first);
//!   not-in-regions returns 0 without arming; a fault returns 0.
//! - C quirk, preserved: on the fault return, `g_fault_armed` is *left
//!   set* (the `siglongjmp` bypasses the `= 0` after the copy) and
//!   `g_fault_jb` still points at the returned frame. A later fault
//!   before any new `sigsetjmp` would `siglongjmp` into that dead frame.
//!   Only `guest_stack_slot` exposes this (the other pads `exit(139)`).
//! - `info` is dereferenced unchecked, as in C: `SA_SIGINFO` delivery
//!   guarantees a valid `siginfo_t`. `si_addr` is read at its Darwin
//!   `__siginfo` offset (24).
//!
//! Integration TODOs:
//! 1. One storage, not two. C defines the TLS in `memory.c:11-13`; this
//!    slice mirrors it with `thread_local!` (`G_FAULT_JB` / `G_FAULT_ARMED`
//!    / `G_FAULT_ADDR`). At integration either delete the C globals and
//!    route every guarded site (listed above) through these accessors and
//!    this handler, or keep C storage and bind these names to it via
//!    `extern "C"` statics. While C and Rust guarded copies are mixed, the
//!    armed flag and jump buffer must be the *same* per-thread objects —
//!    do not run both copies against live traffic.
//! 2. Call `install_fault_handlers()` where C installs at `run_interp`
//!    entry (`interp.c:71-72`), i.e. replace slice 01's install (which
//!    points at the C `fault_handler`) with this file's handler. Never
//!    install both handlers for the same signals. Reinstall-per-entry
//!    (clobbering any guest/foreign `SIGSEGV`/`SIGBUS` disposition) is the
//!    C behaviour being preserved.
//! 3. `SigJmpBuf` is an over-allocated opaque 256-byte, 8-aligned blob:
//!    covers Darwin arm64 `sigjmp_buf` (`int[49]`, 196 bytes) and x86_64
//!    (`int[38]`). Verify `sizeof`/`alignof` before trusting it on any new
//!    target; only libc `sigsetjmp`/`siglongjmp` may touch the storage.
//! 4. Signal-context caveat: a Rust `thread_local!.with(...)` in the
//!    handler is not async-signal-safe in the abstract. It is sound here
//!    only because every armed path touches `G_FAULT_JB`/`G_FAULT_ARMED`
//!    on the faulting thread *before* the guarded copy (lazy TLS init is
//!    already done by the time a fault can be caught). A disarmed fault on
//!    a thread that never ran a guarded copy does first-touch init inside
//!    the handler. Hardening (const-initialised TLS / raw TLS pointers) is
//!    a follow-up, not a silent change.
//! 5. The armed-left-set quirk above is UB-adjacent in C and preserved
//!    verbatim. Fixing it (disarm in the pad, or clear on return) is a
//!    behaviour change needing its own slice + tests.
//! 6. Not ported: `g_cur_pc` (`memory.c:151`, set per fetch at
//!    `interp.c:105`) and the exit-139 diagnostics of the other guarded
//!    sites; `sigaltstack` registration (absent in C — see 08-signals
//!    spec); any guest signal registry. `in_regions` remains C-owned.

use std::cell::{Cell, UnsafeCell};
use std::ffi::{c_int, c_void};
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (Darwin <signal.h>: SIGBUS 10, SIGSEGV 11, SA_ONSTACK 0x1,
// SA_SIGINFO 0x40)
// ---------------------------------------------------------------------------

pub const SIGBUS: c_int = 10;
pub const SIGSEGV: c_int = 11;

/// `SA_ONSTACK` (0x0001): handler runs on the signal stack if one is
/// registered; C never registers one, so this flag is currently inert.
pub const SA_ONSTACK: c_int = 0x1;
/// `SA_SIGINFO` (0x0040): handler receives `(sig, siginfo_t *, void *)`.
pub const SA_SIGINFO: c_int = 0x40;

/// Flags of the C install: `SA_SIGINFO | SA_ONSTACK`, nothing else.
pub const FAULT_HANDLER_FLAGS: c_int = SA_SIGINFO | SA_ONSTACK;

// ---------------------------------------------------------------------------
// Opaque libc layouts (Darwin; std only, own declarations below)
// ---------------------------------------------------------------------------

/// Opaque `sigjmp_buf` storage. Zero-initialised like the C
/// `_Thread_local` (which is zero-filled BSS); content is written only by
/// `sigsetjmp` and consumed only by `siglongjmp` — never touched as data.
/// 32 * u64 = 256 bytes, over-allocated for Darwin arm64 (196 bytes) and
/// x86_64 (152 bytes); see TODO 3.
#[repr(C, align(8))]
pub struct SigJmpBuf {
    words: [u64; 32],
}

impl SigJmpBuf {
    const fn zeroed() -> Self {
        SigJmpBuf { words: [0; 32] }
    }
}

/// Darwin `struct __siginfo` prefix (`sys/signal.h`): `si_addr` is the
/// field `fault_handler` reads, at byte offset 24. Only the prefix up to
/// and including `si_addr` is modelled; the kernel-supplied struct is
/// larger and is only ever accessed through the pointer.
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

#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::offset_of!(SigInfo, si_addr) == 24);

/// Darwin `sigset_t` (`__uint32_t`).
pub type SigSet = u32;

/// `sa_sigaction` handler type; `fault_handler` below matches it (a safe
/// `extern "C" fn` coerces to this `unsafe` fn-pointer type).
pub type SaSigaction = unsafe extern "C" fn(c_int, *mut SigInfo, *mut c_void);

/// Darwin user `struct sigaction` (`sys/signal.h`): handler union, mask,
/// flags — 16 bytes total. (The kernel's `__sigaction` additionally has a
/// trampoline field; libc expects this user layout.)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SigAction {
    pub sa_sigaction: SaSigaction,
    pub sa_mask: SigSet,
    pub sa_flags: c_int,
}

#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<SigAction>() == 16);

extern "C" {
    fn sigsetjmp(env: *mut SigJmpBuf, savemask: c_int) -> c_int;
    fn siglongjmp(env: *mut SigJmpBuf, val: c_int) -> !;
    fn _exit(status: c_int) -> !;
    /// C `sigaction` from `run_interp` (`interp.c:72`); `oact` is NULL there.
    fn sigaction(sig: c_int, act: *const SigAction, oact: *mut SigAction) -> c_int;
    /// C `in_regions(a, sz)` (`tl.h:53`, `memory.c:125`): is `[a, a+sz)`
    /// inside one guest region? Stays C-owned (slice 56).
    fn in_regions(addr: u64, size: u64) -> bool;
}

// ---------------------------------------------------------------------------
// Per-thread fault state (memory.c:11-13; tl.h:40-42)
// ---------------------------------------------------------------------------

thread_local! {
    /// Mirrors `_Thread_local sigjmp_buf g_fault_jb` (`memory.c:11`):
    /// established by `sigsetjmp` in each guarded copy, jumped to by the
    /// handler. `UnsafeCell` because libc writes it through a raw pointer.
    pub static G_FAULT_JB: UnsafeCell<SigJmpBuf> = UnsafeCell::new(SigJmpBuf::zeroed());
    /// Mirrors `_Thread_local volatile sig_atomic_t g_fault_armed`
    /// (`memory.c:11`): 0 = disarmed, 1 = a guarded copy is in flight on
    /// this thread. `sig_atomic_t` is `int` on Darwin, hence `c_int`.
    pub static G_FAULT_ARMED: crate::glue::VolCell<c_int> = crate::glue::VolCell::new(0);
    /// Mirrors `_Thread_local uint64_t g_fault_addr` (`memory.c:13`):
    /// written only by the handler, read by the pads after the jump.
    pub static G_FAULT_ADDR: crate::glue::VolCell<u64> = crate::glue::VolCell::new(0);
}

/// This thread's jump buffer (`g_fault_jb`), as the raw pointer libc wants.
/// Initialises the TLS on first use — in guarded copies this happens
/// before arming, which is what makes the handler-side access safe (TODO 4).
pub fn fault_jb() -> *mut SigJmpBuf {
    G_FAULT_JB.with(|b| b.get())
}

/// `g_fault_armed != 0` on this thread.
pub fn fault_armed() -> bool {
    G_FAULT_ARMED.with(|f| f.get() != 0)
}

/// Set this thread's `g_fault_armed` to 1/0, as the guarded sites do
/// around their copies.
pub fn set_fault_armed(armed: bool) {
    G_FAULT_ARMED.with(|f| f.set(if armed { 1 } else { 0 }));
}

/// This thread's `g_fault_addr` (last faulting address recorded by the
/// handler; 0 until a fault is caught).
pub fn fault_addr() -> u64 {
    G_FAULT_ADDR.with(|a| a.get())
}

// ---------------------------------------------------------------------------
// The handler (memory.c:15-21) and its install (interp.c:71-72)
// ---------------------------------------------------------------------------

/// Port of `fault_handler` (`memory.c:15-21`), `tl.h:50`.
///
/// `ctx` (the `ucontext_t *`) is ignored, as in C. If this thread has a
/// guarded copy armed, record `si_addr` and `siglongjmp` back to it with
/// val == `sig`; otherwise `_exit(128 + sig)` without returning and
/// without any diagnostic. `info` is dereferenced unchecked (SA_SIGINFO
/// guarantees it) — see the header notes.
pub extern "C" fn fault_handler(sig: c_int, info: *mut SigInfo, _ctx: *mut c_void) {
    if fault_armed() {
        // SAFETY: `info` is the siginfo_t the kernel/libc passes to an
        // SA_SIGINFO handler; reading its `si_addr` field is exactly the
        // C dereference. `fault_jb()` was established by sigsetjmp on this
        // thread before arming, per the guarded-copy pattern.
        let addr = unsafe { (*info).si_addr as usize as u64 };
        G_FAULT_ADDR.with(|a| a.set(addr));
        unsafe { siglongjmp(fault_jb(), sig) }
    }
    // SAFETY: `_exit` never returns.
    unsafe { _exit(128 + sig) }
}

/// Port of the `run_interp` install (`interp.c:71-72`): zeroed `sigaction`
/// (mask 0) with `fault_handler` and `SA_SIGINFO | SA_ONSTACK`, installed
/// for `SIGSEGV` then `SIGBUS`, NULL `oact`, both results ignored — exactly
/// as C, including reinstalling (clobbering any previous disposition) on
/// every call. Callers invoke this at interpreter entry.
pub fn install_fault_handlers() {
    let sa = SigAction {
        sa_sigaction: fault_handler,
        sa_mask: 0,
        sa_flags: FAULT_HANDLER_FLAGS,
    };
    // SAFETY: `sa` outlives both calls; oact NULL as in C.
    unsafe {
        let _ = sigaction(SIGSEGV, &sa, ptr::null_mut());
        let _ = sigaction(SIGBUS, &sa, ptr::null_mut());
    }
}

// ---------------------------------------------------------------------------
// Guarded guest-stack read (hostcall.c:155-162)
// ---------------------------------------------------------------------------

/// `a = sp + (uint64_t)idx * 8` with C's wrapping unsigned arithmetic:
/// a negative `idx` sign-extends to `u64` first, then the multiply and add
/// wrap modulo 2^64.
fn guest_stack_slot_addr(sp: u64, idx: c_int) -> u64 {
    sp.wrapping_add((idx as u64).wrapping_mul(8))
}

/// Core of `guest_stack_slot` with the region predicate as a parameter so
/// the guarded-copy logic can be exercised without the C registry;
/// consulted exactly once, on `(a, 8)`, before any arming.
///
/// Faithful to C, including the quirk: when the fault jump lands, this
/// returns 0 *without* clearing `g_fault_armed` (C's `= 0` after the
/// `memcpy` is bypassed by `siglongjmp`) — see header notes. Nothing
/// modified after `sigsetjmp` is relied on after a jump: `v` is written by
/// the copy but only read on the success path.
pub fn guest_stack_slot_with(
    sp: u64,
    idx: c_int,
    in_regions: impl FnOnce(u64, u64) -> bool,
) -> u64 {
    let a = guest_stack_slot_addr(sp, idx);
    if !in_regions(a, 8) {
        return 0;
    }
    let mut v: u64 = 0;
    let jb = fault_jb();
    // SAFETY: `jb` is this thread's TLS SigJmpBuf; sigsetjmp returns 0 here
    // or nonzero (the signal number) via siglongjmp from fault_handler.
    if unsafe { sigsetjmp(jb, 1) } != 0 {
        return 0; // C quirk: g_fault_armed intentionally left set.
    }
    set_fault_armed(true);
    // SAFETY: `a` is the raw guest address C would memcpy from; `v` is a
    // live 8-byte local. A bad `a` faults into fault_handler above.
    unsafe {
        ptr::copy_nonoverlapping(a as *const u8, &mut v as *mut u64 as *mut u8, 8);
    }
    set_fault_armed(false);
    v
}

/// Port of `guest_stack_slot` (`hostcall.c:155-162`): 8 bytes at guest
/// stack slot `idx` (`sp + idx*8`), or 0 when the slot is outside every
/// guest region or the guarded read faults. The region check is the C
/// `in_regions` (slice 56), called exactly as C calls it.
pub fn guest_stack_slot(sp: u64, idx: c_int) -> u64 {
    guest_stack_slot_with(sp, idx, |addr, size| {
        // SAFETY: plain integers in, bool out; the C registry read is the
        // only memory effect, as at any C call site.
        unsafe { in_regions(addr, size) }
    })
}

// ---------------------------------------------------------------------------
// Tests. Each test runs on its own thread, so the thread_locals start at
// their C BSS values (jb zeroed, armed 0, addr 0). The disarmed-handler
// path `_exit(128 + sig)` cannot be unit-tested (it would kill the harness);
// the armed path is exercised both directly and through a real fault on a
// PROT_NONE page.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Darwin mmap constants for the PROT_NONE fault test.
    const PROT_NONE: c_int = 0;
    const MAP_PRIVATE: c_int = 0x0002;
    const MAP_ANON: c_int = 0x1000;

    extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }

    #[test]
    fn tls_starts_disarmed_like_c_bss() {
        assert!(!fault_armed());
        assert_eq!(fault_addr(), 0);
    }

    #[test]
    fn darwin_constants_match_system_headers() {
        assert_eq!((SIGBUS, SIGSEGV), (10, 11));
        assert_eq!((SA_ONSTACK, SA_SIGINFO), (0x1, 0x40));
        assert_eq!(FAULT_HANDLER_FLAGS, SA_ONSTACK | SA_SIGINFO);
        assert!(std::mem::size_of::<SigJmpBuf>() >= 196);
    }

    #[test]
    fn slot_addr_wraps_like_c_unsigned_arithmetic() {
        assert_eq!(guest_stack_slot_addr(0x1000, 0), 0x1000);
        assert_eq!(guest_stack_slot_addr(0x1000, 3), 0x1018);
        // (uint64_t)(-1) * 8 wraps to 2^64 - 8; + 0x1000 wraps to 0xFF8.
        assert_eq!(guest_stack_slot_addr(0x1000, -1), 0xFF8);
    }

    #[test]
    fn not_in_regions_returns_zero_without_arming() {
        let v = guest_stack_slot_with(0x1000, 2, |addr, size| {
            assert_eq!((addr, size), (0x1010, 8));
            false
        });
        assert_eq!(v, 0);
        assert!(!fault_armed());
    }

    #[test]
    fn in_regions_reads_the_slot_and_disarms() {
        let buf = [0xAAAA_AAAA_AAAA_AAAAu64, 0x1234_5678_9ABC_DEF0, 0xCCCC_CCCC_CCCC_CCCC];
        let base = buf.as_ptr() as usize as u64;
        let v = guest_stack_slot_with(base, 1, |addr, size| {
            assert_eq!((addr, size), (base + 8, 8));
            true
        });
        assert_eq!(v, 0x1234_5678_9ABC_DEF0);
        assert!(!fault_armed(), "success path clears the armed flag");
    }

    #[test]
    fn handler_armed_records_addr_and_longjmps_with_signal_number() {
        // Establish a pad the way a guarded copy does, then invoke the
        // handler directly (no hardware fault needed).
        set_fault_addr_for_test(0);
        let jb = fault_jb();
        // SAFETY: establishes this thread's jump buffer for the jump below.
        let jumped = unsafe { sigsetjmp(jb, 1) };
        if jumped != 0 {
            assert_eq!(jumped, SIGSEGV, "val is the signal number itself");
            assert_eq!(fault_addr(), 0x1234);
            set_fault_armed(false);
            return;
        }
        set_fault_armed(true);
        let mut info = SigInfo {
            si_signo: SIGSEGV,
            si_errno: 0,
            si_code: 0,
            si_pid: 0,
            si_uid: 0,
            si_status: 0,
            si_addr: 0x1234usize as *mut c_void,
        };
        fault_handler(SIGSEGV, &mut info, ptr::null_mut());
        panic!("fault_handler must siglongjmp when armed");
    }

    fn set_fault_addr_for_test(addr: u64) {
        G_FAULT_ADDR.with(|a| a.set(addr));
    }

    #[test]
    fn real_fault_returns_zero_and_leaves_armed_set() {
        install_fault_handlers();
        // SAFETY: a fresh anonymous PROT_NONE page; any read from it faults.
        let page = unsafe {
            mmap(
                ptr::null_mut(),
                16_384,
                PROT_NONE,
                MAP_PRIVATE | MAP_ANON,
                -1,
                0,
            )
        };
        assert!(!page.is_null());
        assert_ne!(page as usize, usize::MAX, "MAP_FAILED");
        let page_addr = page as usize as u64;

        let v = guest_stack_slot_with(page_addr, 0, |_, _| true);
        assert_eq!(v, 0, "faulted slot reads as 0, as in C");
        assert_eq!(fault_addr(), page_addr);
        assert!(
            fault_armed(),
            "C quirk preserved: the pad returns without disarming"
        );
        set_fault_armed(false);

        // SAFETY: `page` is the live mapping created above.
        let rc = unsafe { munmap(page, 16_384) };
        assert_eq!(rc, 0);
    }
}
