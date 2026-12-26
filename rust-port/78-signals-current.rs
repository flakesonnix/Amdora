//! Slice 78 — signals, CURRENT behaviour only (audit + port).
//!
//! C sources ported:
//! - `src/memory.c:11-21` — thread-local fault state
//!   (`g_fault_jb`/`g_fault_armed`/`g_fault_addr`) and `fault_handler`:
//!   armed ⇒ record `si_addr`, `siglongjmp(g_fault_jb, sig)`; otherwise
//!   `_exit(128 + sig)`. `ctx`/`ucontext` ignored: no PC repair, no resume,
//!   no guest-handler delivery.
//! - `src/memory.c:151-177` — `g_cur_pc` declaration plus the `rd_mem` /
//!   `wr_mem` slow paths: `sigsetjmp(g_fault_jb, 1)`, on fault print
//!   fault-addr/guest-pc and `exit(139)`; otherwise set
//!   `g_fault_armed = 1`, `memcpy`, clear armed. Here only the
//!   signal/fault-exit primitive is ported (`armed_copy*` below); the
//!   region-validated `rd_mem`/`wr_mem` themselves belong to the memory
//!   slices (54/56) and are not duplicated.
//! - `src/interp.c:69-72` — `run_interp` entry installation:
//!   `memset(&sa, 0, sizeof sa); sa.sa_sigaction = fault_handler;`
//!   `sa.sa_flags = SA_SIGINFO | SA_ONSTACK;`
//!   `sigaction(SIGSEGV, &sa, NULL); sigaction(SIGBUS, &sa, NULL);`
//!   (return values discarded; `sa_mask` therefore empty, flags exactly
//!   `SA_SIGINFO|SA_ONSTACK` — no `SA_RESTART`, no `SA_NODEFER`).
//! - `src/interp.c:105` — `g_cur_pc = cpu.pc` each instruction (feeds the
//!   fault diagnostics above; stale between instructions / in hostcall).
//! - `src/interp.c:797-802, 863` — the other armed-copy sites (SIMD
//!   load/store, successful STLR store): same pattern, print + `exit(139)`;
//!   the STLR site unlocks its mutex before exiting (caller obligation,
//!   noted on `armed_copy_or_exit139`).
//! - `src/interp.c:45-54` — `svc_emulate` (macOS BSD syscall trap,
//!   `x16 & 0x00FFFFFF`): 1=`exit(x0)`, 4=`write`, 3=`read`, default
//!   prints unimplemented-syscall diagnostic and returns -1.
//! - `src/interp.c:121-124` — SVC/BRK/HLT decode in `run_interp`:
//!   SVC with `svc_emulate() < 0`, BRK, HLT all `return 126` from
//!   `run_interp` (BRK/HLT print first). 126 is also the generic
//!   bad-pc/undef code, so callers cannot distinguish these by code alone.
//! - `src/hostcall.c:155-162` — `guest_stack_slot`: stack-arg read that
//!   returns 0 on fault (after an `in_regions` pre-check).
//! - `src/hostcall.c:742-746` — `guest_safe_rd64`: raw 8-byte read that
//!   returns 0/false on fault.
//! - `src/hostcall.c:1635` (`host_call_dispatch`) through the generic tail
//!   at `:2174-2193` — NO signal case exists. `signal`, `sigaction`,
//!   `sigprocmask`, `pthread_sigmask`, `sigaltstack`, `kill`, `raise`,
//!   `pthread_kill`, sigset helpers, `sigpending`, `sigwait*`,
//!   `sigsuspend` (and `tgkill`) all fall through to the generic
//!   `tl_host_call(fn, x0..x5, 8 stack slots)` tail exactly like any other
//!   import. See `GENERICALLY_FORWARDED_SIGNAL_IMPORTS` below.
//! - `src/tl.h:40-43, 50` — declarations of the fault globals/handler
//!   (context only; definitions are in `memory.c` above).
//!
//! ## Current behaviour, precisely (what exists today)
//!
//! 1. Only SIGSEGV (11) and SIGBUS (10) get a tl-installed handler, and it
//!    is installed at every `run_interp` entry (not once at startup, not
//!    per instruction), process-wide, with `oldact=NULL` and returns
//!    ignored. No dispositions are saved, none restored at exit.
//!    `SA_ONSTACK` is set but tl installs no alternate stack anywhere in
//!    `src/` (no `sigaltstack` call), so the kernel silently falls back to
//!    the interrupted thread stack.
//! 2. Reinstallation clobbers a previously guest-forwarded SIGSEGV/SIGBUS
//!    disposition, but only at the *next* `run_interp` entry: forwarding
//!    happens inside an already-running `run_interp`, so until a nested
//!    guest call re-enters, the guest-installed host disposition stands —
//!    and a delivery then executes guest arm64 bytes as host code, dying
//!    via this same `fault_handler` (`_exit(128+sig)` for SEGV/BUS) unless
//!    armed.
//! 3. Armed faults recover to the site that set `sigsetjmp(...,1)`:
//!    `rd_mem`/`wr_mem` and the interp SIMD/STLR sites `exit(139)`
//!    (hard-coded 139 even for SIGBUS); `guest_stack_slot` /
//!    `guest_safe_rd64` swallow the fault and return 0. Unarmed faults
//!    `_exit(128+sig)` (139 for SIGSEGV, 138 for SIGBUS) with no
//!    diagnostic from the handler itself.
//! 4. Preserved C wart: the swallowing sites return without clearing
//!    `g_fault_armed`, and `siglongjmp` skips the clear in every site, so
//!    after a swallowed fault armed stays 1 (stale `g_fault_jb`) until the
//!    next successful armed copy clears it. A fault in between, outside a
//!    fresh `sigsetjmp`, would longjmp into a stale frame. (The plan's §5.1
//!    delivery guard checks `!g_fault_armed`, so this also poisons the
//!    planned guard — see TODOs.)
//! 5. No other signal is touched by tl: all other host dispositions are
//!    whatever the host process started with. Guest `sigprocmask` /
//!    `sigaction` forwarding therefore hands the guest direct control of
//!    the host mask/dispositions (including over SIGSEGV/SIGBUS) — there is
//!    no guest registry, no shadow mask, no saved dispositions.
//! 6. SVC is not signal delivery: SYS_exit(1) calls host `exit()` (flushes
//!    C stdio), read/write set `x0`/`C` from the result, anything else is
//!    -1 → `run_interp` returns 126. BRK/HLT likewise return 126.
//!
//! ## `agents-next/08-signals-mvp.md` — plan only, NOT implemented here
//!
//! (Its line anchors cite an older single-file `src/tl.c`; the anchors in
//! this file cite the current split `memory.c`/`interp.c`/`hostcall.c`.)
//!
//! - §2.1 process-wide `g_guest_sa[32]` registry + pending/raised atomics +
//!   saved host dispositions + `CATCHABLE_MASK` + lock discipline. TODO.
//! - §2.2 main-thread `ThreadCtx` + `tls_cur_ctx` + per-thread
//!   blocked/directed/altstack fields (§6 pthread_create inheritance). TODO.
//! - §2.3 `tl_guest_fn_depth` guard in `run_guest_fn2`. TODO.
//! - §3.1 one-time `tl_signals_init()` in `run_mode`: self-pipe
//!   (CLOEXEC/NONBLOCK), save all dispositions, tl-private host altstack,
//!   `pthread_atfork`. TODO. (Current: per-entry reinstall, interp.c:69-72.)
//! - §3.2 `tl_host_sig_handler` (pipe+pending atomic) and
//!   `tl_sig_apply_host` half-forwarding: guest `SIG_IGN` → host `IGN`;
//!   `SIG_DFL` SIGPIPE/SIGCHLD → host `IGN`; else host handler with
//!   `flags=0` (deliberately no SA_RESTART); fault class = no-op. TODO.
//! - §3.3 signal classes + the SIGPIPE-DFL decision. TODO.
//! - §4 `host_call_dispatch` intercepts (before the generic tail):
//!   `sigaction` §4.1, `signal` §4.2, `sigprocmask`/`pthread_sigmask`
//!   shadow core §4.3, sigset helpers/`sigpending` §4.4, `sigaltstack`
//!   recording §4.5, `kill`/`raise`/`pthread_kill` pending-bits §4.6,
//!   `sigwait`/`sigsuspend` ENOSYS stubs. TODO — current code forwards all.
//! - §5 safe-point delivery in `run_interp` (loop top + post-dispatch),
//!   `tl_deliver_pending` (16-cap, lowest-signum-first, main-thread
//!   preference, SA_RESETHAND reset, mask save/restore, invocation via
//!   `run_guest_fn2(handler, sig, 0)`), §5.3 recorded-default actions
//!   (restore host + re-raise), §5.4 deferred buckets (`SA_SIGINFO`,
//!   fault-origin, `SA_ONSTACK`) — all Option-C-deferred, counted not
//!   crashed into. TODO.
//! - §6 threads/fork/exec rules, §7 `TL_TRACE_SIGNALS` + counters
//!   (`tl_stat_deliveries`, `..._coalesced`, `..._deferred_*`,
//!   `..._eintr_returns`, `..._signals_stubbed`), §9 acceptance tests
//!   (incl. regression: guest null-deref still exits 139 with guest PC
//!   even after a guest SIGSEGV handler is registered). TODO.
//!
//! Integration TODOs:
//! - Unify `SvcCpu` with the `Cpu` of the interp slices (only x0-x30/pc/C
//!   are modelled here, exactly the fields `svc_emulate` touches), and
//!   `FAULT_*`/`CUR_PC` thread-locals with the C `_Thread_local`s — during
//!   transition `fault_handler` and its armed callers must agree on one
//!   `g_fault_jb` per thread; do not run C and Rust copies side by side.
//! - Call `install_fault_handler()` exactly where C does: at the top of
//!   every `run_interp` entry, discard the returned codes there.
//! - `SigJmpBuf` is a 256-byte opaque buffer (Darwin `sigjmp_buf` is
//!   152 bytes on x86_64, verified ≤256 B on arm64); `SigInfo`/`SigAction` mirror the
//!   verified Darwin layouts (104 / 16 bytes, plan §0). Re-check sizes if
//!   the target assumptions ever change.
//! - The stale-armed wart (§4 above) is preserved for fidelity; fixing it
//!   (clear armed on the fault-return paths) should be a deliberate,
//!   separate change, ideally with the §5 delivery guard landing.
//! - `with_fault_armed`'s closure must stay a plain copy in the C style:
//!   no Rust destructors / locks held across it (the STLR site unlocks
//!   *before* its exit-139 path, not inside the copy).

use std::cell::{Cell, UnsafeCell};
use std::ffi::{c_int, c_long, c_ulong, c_uint, c_void};
use std::ptr;

// ---------------------------------------------------------------------------
// Darwin signal constants (host == guest ABI on Darwin, plan §0)
// ---------------------------------------------------------------------------

pub const SIGBUS: c_int = 10;
pub const SIGSEGV: c_int = 11;
/// Recorded-documentation values only: no registry exists today (§2.1 TODO).
pub const SIGPIPE: c_int = 13;
pub const SIG_DFL: usize = 0;
pub const SIG_IGN: usize = 1;
#[allow(dead_code)]
pub const SIG_ERR: usize = usize::MAX;

pub const SA_ONSTACK: c_int = 0x0001;
pub const SA_RESTART: c_int = 0x0002;
pub const SA_RESETHAND: c_int = 0x0004;
pub const SA_NODEFER: c_int = 0x0010;
pub const SA_SIGINFO: c_int = 0x0040;

/// `exit(139)` hard-coded by every armed `rd_mem`/`wr_mem`/SIMD/STLR site,
/// regardless of which signal actually arrived (`memory.c:159,173`,
/// `interp.c:797,801,863`).
pub const EXIT_ON_ARMED_GUEST_FAULT: c_int = 139;
/// `run_interp` return for unimplemented SVC (-1 from `svc_emulate`),
/// BRK, and HLT (`interp.c:122-124`).
pub const RUN_INTERP_TRAP_RETURN: c_int = 126;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// Darwin `struct sigaction` (16 B): handler@0, `sa_mask` (u32)@8,
/// `sa_flags` (int)@12 (plan §0, re-verified on this host).
pub type SigActionFn = extern "C" fn(c_int, *mut SigInfo, *mut c_void);
pub type SigsetT = u32;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SigAction {
    /// Union slot: read as `sa_sigaction` (tl always installs this form).
    pub sa_sigaction: Option<SigActionFn>,
    pub sa_mask: SigsetT,
    pub sa_flags: c_int,
}

impl SigAction {
    pub const fn zeroed() -> Self {
        Self {
            sa_sigaction: None,
            sa_mask: 0,
            sa_flags: 0,
        }
    }
}

/// Darwin `siginfo_t` (104 B): six int/pid/uid fields, then `si_addr`@24,
/// `si_value`, `si_band`, 7-word pad (plan §0). Only `si_addr` is read.
#[repr(C)]
#[derive(Debug)]
pub struct SigInfo {
    pub si_signo: c_int,
    pub si_errno: c_int,
    pub si_code: c_int,
    pub si_pid: c_int,
    pub si_uid: c_uint,
    pub si_status: c_int,
    pub si_addr: *mut c_void,
    pub si_value: u64,
    pub si_band: c_long,
    pub pad: [c_ulong; 7],
}

/// Opaque `sigjmp_buf` storage. 256 B covers Darwin x86_64 (152 B,
/// verified) and arm64 (verified ≤256 B at compile time).
#[repr(C, align(16))]
pub struct SigJmpBuf {
    _words: [u64; 32],
}

impl SigJmpBuf {
    pub const fn new() -> Self {
        Self { _words: [0; 32] }
    }
}

impl Default for SigJmpBuf {
    fn default() -> Self {
        Self::new()
    }
}

extern "C" {
    fn sigaction(signum: c_int, act: *const SigAction, oldact: *mut SigAction) -> c_int;
    fn sigsetjmp(env: *mut SigJmpBuf, savemask: c_int) -> c_int;
    fn siglongjmp(env: *mut SigJmpBuf, val: c_int) -> !;
    fn _exit(status: c_int) -> !;
    fn exit(status: c_int) -> !;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    /// `memory.c:125` — guest-region predicate (memory slices own it).
    fn in_regions(addr: u64, size: u64) -> bool;
}

// ---------------------------------------------------------------------------
// Fault state (`memory.c:11-13,151`; `_Thread_local` in C)
// ---------------------------------------------------------------------------

thread_local! {
    /// `g_fault_jb` (`memory.c:11`).
    pub static FAULT_JB: UnsafeCell<SigJmpBuf> = UnsafeCell::new(SigJmpBuf::new());
    /// `g_fault_armed` (`memory.c:11`, `volatile sig_atomic_t`; C int here).
    pub static FAULT_ARMED: crate::glue::VolCell<c_int> = crate::glue::VolCell::new(0);
    /// `g_fault_addr` (`memory.c:13`).
    pub static FAULT_ADDR: crate::glue::VolCell<u64> = crate::glue::VolCell::new(0);
    /// `g_cur_pc` (`memory.c:151`, set per-insn at `interp.c:105`).
    pub static CUR_PC: Cell<u64> = Cell::new(0);
}

pub fn fault_armed() -> bool {
    FAULT_ARMED.with(|a| a.get() != 0)
}

pub fn set_fault_armed(armed: bool) {
    FAULT_ARMED.with(|a| a.set(armed as c_int));
}

pub fn fault_addr() -> u64 {
    FAULT_ADDR.with(|a| a.get())
}

pub fn set_fault_addr(addr: u64) {
    FAULT_ADDR.with(|a| a.set(addr));
}

pub fn cur_pc() -> u64 {
    CUR_PC.with(|p| p.get())
}

pub fn set_cur_pc(pc: u64) {
    CUR_PC.with(|p| p.set(pc));
}

// ---------------------------------------------------------------------------
// `fault_handler` (`memory.c:15-21`) and its installation (`interp.c:71-72`)
// ---------------------------------------------------------------------------

/// What the handler does, decided purely so it can be tested without
/// raising a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultDecision {
    /// Armed: record `si_addr`, `siglongjmp(g_fault_jb, sig)`.
    LongJump,
    /// Unarmed: `_exit(128 + sig)` — 139 SIGSEGV, 138 SIGBUS.
    Exit(c_int),
}

pub const fn unarmed_exit_code(sig: c_int) -> c_int {
    128 + sig
}

pub const fn fault_decision(armed: bool, sig: c_int) -> FaultDecision {
    if armed {
        FaultDecision::LongJump
    } else {
        FaultDecision::Exit(unarmed_exit_code(sig))
    }
}

/// Port of `fault_handler` (`memory.c:15-21`). Async-signal context: no
/// locks, no allocation, no guest dispatch — exactly as in C. (`ctx` is
/// unused in C too; nothing repairs the faulting PC.)
///
/// Minor deviation: C dereferences `info` unconditionally on the armed
/// path; this port substitutes addr 0 for a null `info` (the kernel always
/// supplies one for `SA_SIGINFO`, so this is unreachable in practice).
pub extern "C" fn fault_handler(sig: c_int, info: *mut SigInfo, _ctx: *mut c_void) {
    match fault_decision(fault_armed(), sig) {
        FaultDecision::LongJump => {
            let addr = if info.is_null() {
                0
            } else {
                // SAFETY: `SA_SIGINFO` delivery guarantees a valid
                // `siginfo_t` (same contract `si_addr` reads rely on in C).
                unsafe { (*info).si_addr as usize as u64 }
            };
            set_fault_addr(addr);
            FAULT_JB.with(|jb| {
                // SAFETY: the armed site set this buffer via `sigsetjmp`
                // on this thread just before arming; never returns.
                unsafe { siglongjmp(jb.get(), sig) }
            })
        }
        FaultDecision::Exit(code) => {
            // SAFETY: `_exit` is async-signal-safe and diverges, as in C.
            unsafe { _exit(code) }
        }
    }
}

/// The exact `struct sigaction` built at `interp.c:71`: zeroed, then
/// handler + `SA_SIGINFO|SA_ONSTACK` (mask stays empty, no SA_RESTART).
pub fn fault_sigaction() -> SigAction {
    let mut sa = SigAction::zeroed();
    sa.sa_sigaction = Some(fault_handler);
    sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
    sa
}

/// Port of the two installs at `interp.c:72`, in C's order (SEGV, then BUS).
/// C discards both returns; they are returned here only so a call site may
/// discard them identically (and tests can observe success).
pub fn install_fault_handler() -> (c_int, c_int) {
    let sa = fault_sigaction();
    // SAFETY: `sa` outlives both calls; `oldact` null matches C.
    let segv = unsafe { sigaction(SIGSEGV, &sa, ptr::null_mut()) };
    let bus = unsafe { sigaction(SIGBUS, &sa, ptr::null_mut()) };
    (segv, bus)
}

// ---------------------------------------------------------------------------
// Armed-copy fault recovery (`memory.c:159-161,173-175`; `hostcall.c:159-160,
// 743-744`; `interp.c:797-802,863`)
// ---------------------------------------------------------------------------

/// The `sigsetjmp(g_fault_jb, 1)` … arm … copy … disarm sequence shared by
/// every armed site. On fault, longjmp skips the disarm — armed is left
/// set, exactly as in C (see the stale-armed wart in the header). `Err(v)`
/// carries the nonzero value `sigsetjmp` returns on the second pass,
/// i.e. the signal number `fault_handler` passed to `siglongjmp`.
///
/// # Safety
/// `f` must be a plain memory copy in the C style: it runs between
/// `sigsetjmp` and a possible `siglongjmp` back into this function, so it
/// must not hold Rust-only guards that need unwinding.
pub unsafe fn with_fault_armed<F: FnOnce()>(f: F) -> Result<(), c_int> {
    FAULT_JB.with(|jb| {
        // SAFETY: caller guarantees `f` is a plain copy (see above); the
        // buffer is this thread's own `FAULT_JB`.
        let jumped = unsafe { sigsetjmp(jb.get(), 1) };
        if jumped != 0 {
            return Err(jumped);
        }
        set_fault_armed(true);
        f();
        set_fault_armed(false);
        Ok(())
    })
}

/// Armed `memcpy((void*)dst, (void*)src, n)` — the operation at every
/// armed site quoted above.
///
/// # Safety
/// `src[..n]` must be readable, `dst[..n]` writable, non-overlapping —
/// the same contract C's `memcpy` sites assume (faults are the recovery
/// path, not a licence for invalid ranges in Rust's model).
pub unsafe fn armed_copy(dst: *mut u8, src: *const u8, n: usize) -> Result<(), c_int> {
    // SAFETY: forwarded from this function's contract.
    unsafe {
        with_fault_armed(|| unsafe { ptr::copy_nonoverlapping(src, dst, n) })
    }
}

/// Armed copy whose fault path is the `rd_mem`/`wr_mem` ending: print
/// `tl-run: guest memory fault {reading|writing} <addr> at pc=<pc>` and
/// `exit(139)` (always 139, whichever signal arrived).
///
/// # Safety
/// Same contract as `armed_copy`. Callers holding a lock across the copy
/// must release it before calling this (cf. interp.c:863 unlock-then-exit);
/// `exit` here does not return to release anything.
pub unsafe fn armed_copy_or_exit139(dst: *mut u8, src: *const u8, n: usize, reading: bool) {
    match unsafe { armed_copy(dst, src, n) } {
        Ok(()) => {}
        Err(_sig) => {
            eprintln!(
                "tl-run: guest memory fault {} {:#x} at pc={:#x}",
                if reading { "reading" } else { "writing" },
                fault_addr(),
                cur_pc()
            );
            // SAFETY: diverges; C uses `exit` (stdio flush), not `_exit`.
            unsafe { exit(EXIT_ON_ARMED_GUEST_FAULT) }
        }
    }
}

/// Port of `guest_safe_rd64` (`hostcall.c:742-746`): armed 8-byte read,
/// `None` on fault (leaving armed set, as in C). Callers do their own
/// `in_regions` gating, as C's do.
pub fn guest_safe_read_u64(addr: u64) -> Option<u64> {
    let mut v: u64 = 0;
    let dst = &mut v as *mut u64 as *mut u8;
    // SAFETY: 8 writable bytes in `v`; `addr` is the guest pointer C's
    // memcpy attempts (host pointers share this address space in tl).
    match unsafe { armed_copy(dst, addr as *const u8, 8) } {
        Ok(()) => Some(v),
        Err(_) => None,
    }
}

/// Port of `guest_stack_slot` (`hostcall.c:155-162`): 0 when the slot is
/// outside guest regions (no fault attempted) or the read faults;
/// `sp + idx*8` wraps exactly as C's unsigned arithmetic.
// TODO(78): unify `in_regions` with the memory slice's owner.
pub fn guest_stack_slot(sp: u64, idx: u64) -> u64 {
    let a = sp.wrapping_add(idx.wrapping_mul(8));
    // SAFETY: plain integers; the C predicate is a pure registry query.
    if !unsafe { in_regions(a, 8) } {
        return 0;
    }
    guest_safe_read_u64(a).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// SVC / BRK / HLT (`interp.c:45-54, 121-124`)
// ---------------------------------------------------------------------------

pub const TRAP_MASK: u32 = 0xFFE0_001F;
pub const SVC_BASE: u32 = 0xD400_0001;
pub const BRK_BASE: u32 = 0xD420_0000;
pub const HLT_BASE: u32 = 0xD440_0000;

/// The three exception encodings `run_interp` dispatches on at
/// `interp.c:122-124` (mask `0xFFE0001F`: imm16 and Rt fields ignored).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trap {
    Svc,
    Brk,
    Hlt,
}

pub const fn classify_trap(insn: u32) -> Option<Trap> {
    match insn & TRAP_MASK {
        SVC_BASE => Some(Trap::Svc),
        BRK_BASE => Some(Trap::Brk),
        HLT_BASE => Some(Trap::Hlt),
        _ => None,
    }
}

/// Minimal view of `Cpu` (`tl.h:61`) holding exactly the fields
/// `svc_emulate` reads/writes: x0-x30, pc, and the C flag as `carry`.
/// TODO(78): merge with the interp slices' `Cpu`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SvcCpu {
    pub x: [u64; 31],
    pub pc: u64,
    pub carry: bool,
}

impl SvcCpu {
    pub const fn new() -> Self {
        Self {
            x: [0; 31],
            pc: 0,
            carry: false,
        }
    }
}

/// What a SYS_ trap asks for, extracted without side effects (so the
/// mapping — incl. the macOS class strip — is testable; fd/buffer/len are
/// C's `(int)`/`(void*)(uintptr_t)`/`size_t` casts of x0/x1/x2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvcAction {
    /// SYS_exit(1): host `exit((int)x0)` — diverges, never returns -1.
    Exit(c_int),
    /// SYS_read(3).
    Read { fd: c_int, buf: u64, len: usize },
    /// SYS_write(4).
    Write { fd: c_int, buf: u64, len: usize },
    /// Anything else: diagnostic + -1 (`interp.c:52`).
    Unimplemented(u64),
}

pub const fn classify_svc(nr_raw: u64, x0: u64, x1: u64, x2: u64) -> SvcAction {
    match nr_raw & 0x00FF_FFFF {
        1 => SvcAction::Exit(x0 as c_int),
        3 => SvcAction::Read {
            fd: x0 as c_int,
            buf: x1,
            len: x2 as usize,
        },
        4 => SvcAction::Write {
            fd: x0 as c_int,
            buf: x1,
            len: x2 as usize,
        },
        nr => SvcAction::Unimplemented(nr),
    }
}

/// Port of `svc_emulate` (`interp.c:45-54`). Returns 0 after read/write
/// (`x0` = result bit-pattern, `carry` = result < 0), -1 for an
/// unimplemented number (diagnostic printed, regs untouched), and never
/// returns for SYS_exit.
pub fn svc_emulate(cpu: &mut SvcCpu) -> c_int {
    match classify_svc(cpu.x[16], cpu.x[0], cpu.x[1], cpu.x[2]) {
        SvcAction::Exit(code) => {
            // SAFETY: diverges, as C's `exit`; flushes C stdio.
            unsafe { exit(code) }
        }
        SvcAction::Read { fd, buf, len } => {
            // SAFETY: host read(2) on C's guest pointer, per C.
            let r = unsafe { read(fd, buf as *mut c_void, len) };
            cpu.x[0] = r as u64;
            cpu.carry = r < 0;
            0
        }
        SvcAction::Write { fd, buf, len } => {
            // SAFETY: host write(2) on C's guest pointer, per C.
            let r = unsafe { write(fd, buf as *const c_void, len) };
            cpu.x[0] = r as u64;
            cpu.carry = r < 0;
            0
        }
        SvcAction::Unimplemented(nr) => {
            eprintln!(
                "tl-run: unimplemented svc syscall {nr} at pc={:#x}",
                cpu.pc
            );
            -1
        }
    }
}

/// BRK at `pc` (`interp.c:123`): diagnostic, then the 126 return.
pub fn handle_brk(pc: u64) -> c_int {
    eprintln!("tl-run: BRK at pc={pc:#x}");
    RUN_INTERP_TRAP_RETURN
}

/// HLT at `pc` (`interp.c:124`): diagnostic, then the 126 return.
pub fn handle_hlt(pc: u64) -> c_int {
    eprintln!("tl-run: HLT at pc={pc:#x}");
    RUN_INTERP_TRAP_RETURN
}

/// Outcome of the `interp.c:122-124` dispatch block, for the loop to map
/// onto `continue` / `return 126` at exactly C's position (after fetch,
/// before all other decode; `pc` is the SVC/BRK/HLT instruction's own PC).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrapStep {
    /// SVC handled: `cpu.pc` already advanced to `next_pc` (`continue`).
    Continue,
    /// `run_interp` returns this code (126) with no pc advance.
    Return(c_int),
}

pub fn dispatch_trap(cpu: &mut SvcCpu, insn: u32, pc: u64, next_pc: u64) -> Option<TrapStep> {
    match classify_trap(insn)? {
        Trap::Svc => {
            if svc_emulate(cpu) < 0 {
                Some(TrapStep::Return(RUN_INTERP_TRAP_RETURN))
            } else {
                cpu.pc = next_pc;
                Some(TrapStep::Continue)
            }
        }
        Trap::Brk => Some(TrapStep::Return(handle_brk(pc))),
        Trap::Hlt => Some(TrapStep::Return(handle_hlt(pc))),
    }
}

// ---------------------------------------------------------------------------
// Generic forwarding of signal imports (CURRENT: no interception)
// ---------------------------------------------------------------------------

/// Imports that today fall through `host_call_dispatch` to the generic
/// `tl_host_call` tail (`hostcall.c:2174-2193`) — i.e. are forwarded to the
/// host with guest register/stack arguments verbatim. This list is an
/// audit artefact of current behaviour, NOT a dispatch table: no case for
/// any of these may be added here until the §4 intercept slice lands.
// TODO(78/08 §4): replace forwarding with the planned intercepts.
pub const GENERICALLY_FORWARDED_SIGNAL_IMPORTS: &[&str] = &[
    "signal",
    "sigaction",
    "sigprocmask",
    "pthread_sigmask",
    "sigaltstack",
    "kill",
    "raise",
    "pthread_kill",
    "tgkill",
    "sigemptyset",
    "sigfillset",
    "sigaddset",
    "sigdelset",
    "sigismember",
    "sigpending",
    "sigsuspend",
    "sigwait",
    "sigwaitinfo",
];

/// `resolve_symbol` strips one leading Mach-O underscore before storage
/// (`hostcall.c:73`), which is the form `host_call_dispatch` compares.
pub fn bare_import_name(name: &str) -> &str {
    name.strip_prefix('_').unwrap_or(name)
}

/// True iff `name` (either spelling) is currently forwarded generically
/// rather than intercepted — currently every signal import above.
pub fn forwarded_generically(name: &str) -> bool {
    GENERICALLY_FORWARDED_SIGNAL_IMPORTS.contains(&bare_import_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn darwin_layouts_match_plan_section_0() {
        assert_eq!(size_of::<SigAction>(), 16);
        assert_eq!(size_of::<SigsetT>(), 4);
        assert_eq!(size_of::<SigInfo>(), 104);
        assert_eq!(std::mem::offset_of!(SigInfo, si_addr), 24);
        assert_eq!(std::mem::offset_of!(SigAction, sa_mask), 8);
        assert_eq!(std::mem::offset_of!(SigAction, sa_flags), 12);
    }

    #[test]
    fn fault_sigaction_is_exactly_the_c_struct() {
        let sa = fault_sigaction();
        assert_eq!(sa.sa_sigaction, Some(fault_handler as SigActionFn));
        assert_eq!(sa.sa_mask, 0);
        assert_eq!(sa.sa_flags, SA_SIGINFO | SA_ONSTACK);
        assert_eq!(sa.sa_flags, 0x0041);
        assert_eq!(sa.sa_flags & SA_RESTART, 0, "C sets no SA_RESTART");
        assert_eq!(sa.sa_flags & SA_NODEFER, 0, "C sets no SA_NODEFER");
    }

    #[test]
    fn install_fault_handler_succeeds_for_segv_and_bus() {
        assert_eq!(install_fault_handler(), (0, 0));
    }

    #[test]
    fn unarmed_faults_exit_128_plus_sig() {
        assert_eq!(fault_decision(false, SIGSEGV), FaultDecision::Exit(139));
        assert_eq!(fault_decision(false, SIGBUS), FaultDecision::Exit(138));
        assert_eq!(fault_decision(true, SIGSEGV), FaultDecision::LongJump);
        assert_eq!(fault_decision(true, SIGBUS), FaultDecision::LongJump);
        // ...while armed exits in rd_mem/wr_mem are hard-coded 139:
        assert_eq!(EXIT_ON_ARMED_GUEST_FAULT, 139);
    }

    #[test]
    fn armed_copy_success_clears_armed() {
        let src = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let mut dst = [0u8; 8];
        let r = unsafe {
            armed_copy(
                dst.as_mut_ptr(),
                src.as_ptr(),
                8,
            )
        };
        assert_eq!(r, Ok(()));
        assert_eq!(dst, src);
        assert!(!fault_armed());
        assert_eq!(guest_safe_read_u64(src.as_ptr() as u64), Some(u64::from_le_bytes(src)));
    }

    #[test]
    fn armed_fault_is_recovered_and_leaves_armed_set() {
        // Exercises the real handler: install, then an armed read of addr 0.
        assert_eq!(install_fault_handler(), (0, 0));
        set_cur_pc(0x1000);
        set_fault_armed(false);
        assert_eq!(guest_safe_read_u64(0), None);
        // C wart preserved: siglongjmp skipped the disarm.
        assert!(fault_armed(), "stale-armed wart (header section 4)");
        assert_eq!(fault_addr(), 0);
        set_fault_armed(false); // test cleanup only
    }

    #[test]
    fn trap_decode_masks_imm_and_rt() {
        assert_eq!(classify_trap(0xD400_0001), Some(Trap::Svc));
        assert_eq!(classify_trap(0xD400_0001 | (0x1234 << 5) | 9), Some(Trap::Svc));
        assert_eq!(classify_trap(0xD420_0000), Some(Trap::Brk));
        assert_eq!(classify_trap(0xD420_0000 | (7 << 5)), Some(Trap::Brk));
        assert_eq!(classify_trap(0xD440_0000), Some(Trap::Hlt));
        assert_eq!(classify_trap(0xD503_201F), None); // NOP hint-space
        assert_eq!(classify_trap(0), None);
    }

    #[test]
    fn svc_number_strips_macos_class() {
        let unix = 0x200_0000u64; // SYS_class mask in C comment, interp.c:47
        assert_eq!(
            classify_svc(unix | 1, 0x1_0000_0007, 0, 0),
            SvcAction::Exit(7)
        );
        assert_eq!(
            classify_svc(unix | 4, 2, 0x1000, 9),
            SvcAction::Write {
                fd: 2,
                buf: 0x1000,
                len: 9
            }
        );
        assert_eq!(
            classify_svc(3, 0, 0x2000, 4),
            SvcAction::Read {
                fd: 0,
                buf: 0x2000,
                len: 4
            }
        );
        assert_eq!(classify_svc(unix | 77, 0, 0, 0), SvcAction::Unimplemented(77));
        // Bits above the 24-bit mask are stripped too (C: & 0x00FFFFFF).
        assert_eq!(classify_svc(0xAB00_0001, 3, 0, 0), SvcAction::Exit(3));
    }

    #[test]
    fn svc_read_from_dev_null_and_unimplemented_minus_one() {
        use std::os::unix::io::IntoRawFd;
        let file = std::fs::File::open("/dev/null").unwrap();
        let fd = file.into_raw_fd();
        let mut buf = [0u8; 4];
        let mut cpu = SvcCpu::new();
        cpu.x[16] = 3;
        cpu.x[0] = fd as u64;
        cpu.x[1] = buf.as_mut_ptr() as u64;
        cpu.x[2] = 4;
        cpu.pc = 0x1000;
        assert_eq!(svc_emulate(&mut cpu), 0);
        assert_eq!(cpu.x[0], 0); // EOF
        assert!(!cpu.carry);
        // SAFETY: fd owned by this test via into_raw_fd.
        unsafe {
            close(fd);
        }

        let mut cpu = SvcCpu::new();
        cpu.x[16] = 0x200_0000 | 77;
        cpu.pc = 0x1004;
        assert_eq!(svc_emulate(&mut cpu), -1);
        assert_eq!(cpu.x[0], 0, "unimplemented SVC leaves regs untouched");
    }

    #[test]
    fn brk_hlt_and_unimplemented_svc_return_126_without_advance() {
        assert_eq!(handle_brk(0x2000), RUN_INTERP_TRAP_RETURN);
        assert_eq!(handle_hlt(0x2004), RUN_INTERP_TRAP_RETURN);

        let mut cpu = SvcCpu::new();
        cpu.pc = 0x3000;
        cpu.x[16] = 999;
        assert_eq!(
            dispatch_trap(&mut cpu, SVC_BASE, 0x3000, 0x3004),
            Some(TrapStep::Return(126))
        );
        assert_eq!(cpu.pc, 0x3000, "trap return must not advance pc");
    }

    #[test]
    fn all_signal_imports_forward_generically_today() {
        for name in GENERICALLY_FORWARDED_SIGNAL_IMPORTS {
            assert!(forwarded_generically(name), "{name}");
            assert!(forwarded_generically(&format!("_{name}")), "_{name}");
        }
        assert!(!forwarded_generically("atexit"));
        assert!(!forwarded_generically("pthread_create"));
        assert_eq!(bare_import_name("__sigaction"), "_sigaction"); // one strip
        assert_eq!(bare_import_name("signal"), "signal");
    }
}
