//! Slice 61 — host-call dispatch core: GP/FP/variadic marshaling
//! skeleton, the generic call path, and the intercept ordering of
//! `host_call_dispatch`.
//!
//! C sources ported:
//! - `src/hostcall.c:7-17` — `variadic_fixed`: the fixed-arity table
//!   (returned name + `fixed` count). Ported verbatim, including
//!   `printf_chk`/`__printf_chk` at 5.
//! - `src/hostcall.c:146-154` — `math_fp_nargs`: 1/2/3 FP-arg
//!   classification (`fma(f)` = 3 checked first, `ldexp`/`scalbn` = 1
//!   "plus 1 GP int arg"). The one-/two-arg name lists are preserved
//!   exactly, including absences (no `exp2f`/`log2f`/`log10f`).
//! - `src/hostcall.c:155-162` — `guest_stack_slot`: 8-byte slot at
//!   `sp + idx*8`, 0 when outside guest regions or on fault, guarded
//!   by the `sigsetjmp`/`g_fault_armed` pair.
//! - `src/hostcall.c:163-219` — `try_printf_fp`: the FP-aware
//!   variadic-printf marshaling (format scan rejecting positional
//!   conversions and `%Lf`, then GP/stack + FP slot assignment).
//!   This is marshaling, not an intercept body, so it is ported in
//!   full rather than stubbed.
//! - `src/hostcall.c:1635-2194` — `host_call_dispatch`, skeleton
//!   only: the *order* of every intercept check, the FP-math path
//!   (`:2087-2097`), the `variadic_fixed` then `try_printf_fp`
//!   test (`:2098`), and the generic path (`:2174-2193`: `a[6]` from
//!   `cpu.x`, Darwin-arm64 variadic stack restaging, `sbuf[16]`
//!   copy with `ns = 8`, `ret_pc` saved before the call,
//!   `tl_host_call`, `x0 = (uint64_t)r`, `pc = strip_pac(ret_pc)`).
//! - `src/tl.h:28-32` — `tl_host_call` / `tl_host_call_fp`
//!   declarations; `src/tl.h:38` — `g_trace_imports`; `src/tl.h:61-63`
//!   — `Cpu` layout and the `_Thread_local Cpu cpu` declaration
//!   (storage mirrors in interp.c/hostcall.c stay C-owned; see TODOs).
//! - Referenced, not ported here: GCD block helpers
//!   (`src/hostcall.c:1609-1633`), the libc++ string-layout helpers
//!   (`:1565-1608`), and every specialized intercept body (`:1636-2086`,
//!   `:2099-2173`) — those are the named stubs below. The sret table
//!   data itself (`:2135-2141`) *is* ported as `SRET_TABLE`.
//!
//! Ordering note (C is authoritative): within `host_call_dispatch`
//! the filesystem **path block (`:2099`) precedes the sret table
//! (`:2133`) which precedes the `basic_string` member wrapper
//! (`:2156`)**. The slice brief lists those three groups in a
//! different order; the sequence implemented in
//! `dispatch_host_call` follows the C file, because the path block
//! must win for `__fs10filesystem` names and the sret table must be
//! consulted before the generic `basic_string` wrapper.
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - Every handled intercept ends `cpu.pc = strip_pac(cpu.x[30])`
//!   (here: `finish`). The generic path instead saves
//!   `ret_pc = cpu.x[30]` *before* `tl_host_call` and restores from
//!   the saved copy, since the host call may disturb guest registers.
//! - Results are `(uint64_t)(long)r`: the `long` return is
//!   bit-preserved into `x0`, never sign-mangled.
//! - Generic non-variadic path always passes a non-null stack array
//!   with `ns = 8` (slots `[sp]..[sp+56]`), even if the callee takes
//!   fewer arguments. Variadic path: `a[fixed..6]` are restaged from
//!   stack slots `0..(6-fixed)`, then `sbuf[0..8]` from slots
//!   `rem..rem+8` where `rem = max(6-fixed, 0)`; Darwin arm64 puts
//!   *all* varargs on the stack in 8-byte slots.
//! - FP math path: FP inputs are only the low limbs `cpu.v[i][0]`
//!   widened to `unsigned __int128`; the stack pointer passed to
//!   `tl_host_call_fp` aliases the guest stack directly (no copy)
//!   when `in_regions(sp, 64)`, else null/`0`; the 128-bit output is
//!   copied back over `cpu.v[0]` (both limbs) while `x0` also gets
//!   the `long` return.
//! - `guest_stack_slot` on fault returns 0 *without* clearing
//!   `g_fault_armed` — C returns from inside the `sigsetjmp` branch
//!   before the disarm store. Preserved verbatim (see the function).
//! - Trace lines under `g_trace_imports` keep the C `fprintf`
//!   formats (`%#llx` renders here via `c_hex`: `0` for zero,
//!   `0x…` otherwise, exactly like the `#` flag).
//!
//! Integration TODOs:
//! 1. Unify the locally defined `Cpu` and the `CPU` thread-local
//!    with slices 01/54 and the C `_Thread_local Cpu cpu`
//!    (`interp.c`, `tl.h:62`). This slice uses an `UnsafeCell` (not
//!    a `RefCell`) so a re-entrant host call dispatching back into
//!    guest code sees the same shared mutable CPU C sees; a borrow
//!    check would panic where C simply shares the global.
//! 2. Unify `FAULT_JB`/`FAULT_ARMED` with `memory.c`'s
//!    `_Thread_local g_fault_jb`/`g_fault_armed` (`tl.h:40-41`), or
//!    install the Rust fault handler from slice 20. As written, the
//!    local mirror is invisible to C's `fault_handler`, so the
//!    fault guard in `guest_stack_slot` only protects faults if the
//!    handler and the armed flag are the same storage at link time.
//! 3. Replace every `try_*` stub with its specialized body from the
//!    slice that ports it (GCD blocks; dyld/`proc_pidpath`/
//!    `sysctlbyname`; TLS/`__call_once`/`pthread_once`, qsort/bsearch,
//!    mmap family, exit family, `objc_msgSend`, pthread family,
//!    readdir, ObjC property/retain/alloc/getClass families, dlopen
//!    family; filesystem path block; sret table body; `basic_string`
//!    member wrapper). Each stub carries its C line range and its
//!    fallthrough conditions. Until then this is a skeleton only:
//!    a matched name falls through to the FP/generic path instead
//!    of being intercepted — do not ship the stubs as-is. Names
//!    whose C bodies handle *unconditionally* once matched
//!    (`NSGetExecutablePath`, the dyld spellings, `dlerror`,
//!    `dlsym`) and names whose bodies diverge (`exit`, `_exit`,
//!    `_Exit`, `pthread_exit`) are flagged on their stubs.
//! 4. `tl_host_call_fp` takes `unsigned __int128 *` in C; this slice
//!    uses `*mut u128`. Verify the ABI (16-byte alignment) at
//!    integration on the target before relying on it.
//! 5. The C entry point converts the name with
//!    `CStr::to_str().unwrap_or("")`. Import names are ASCII in
//!    practice, but a non-UTF-8 name would mismatch where C
//!    `strcmp` compares bytes; switch the core to `&[u8]` if that
//!    case ever becomes real.

use std::cell::{Cell, UnsafeCell};
use std::ffi::{c_char, c_int, c_long, c_void, CStr};
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (hostcall.c dispatch/marshaling values)
// ---------------------------------------------------------------------------

/// Generic-path stack staging: `uint64_t sbuf[16]` in C, but both the
/// variadic and non-variadic branches fill exactly slots `0..8` and
/// pass `ns = 8`.
pub const GENERIC_STACK_SLOTS: usize = 8;
/// Buffer size of the C `sbuf[16]` (zero-initialised; only the first
/// `GENERIC_STACK_SLOTS` entries are ever staged by the generic path).
pub const GENERIC_SBUF_LEN: usize = 16;
/// FP register staging width: `unsigned __int128 fp[8]` in both the
/// FP-math path and `try_printf_fp`.
pub const FP_REGS: usize = 8;
/// `try_printf_fp` reads at most this many format bytes
/// (`for (i = 0; i < 2000; i++)` into `char fmt[2048]`).
pub const PRINTF_FMT_MAX_READ: u64 = 2000;
/// `try_printf_fp` accepts only `1 <= fixed <= 3`.
pub const PRINTF_FP_MAX_FIXED: c_int = 3;

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODO 1)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (the flag `V` renamed `v_flag`, as in slice 01, because `v` is the
/// SIMD register file `uint64_t v[32][2]`). A fresh value is all-zero,
/// matching the zero-initialised C thread-local.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool,
    pub v: [[u64; 2]; 32],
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
            v_flag: false,
            v: [[0; 2]; 32],
        }
    }
}

thread_local! {
    /// Mirrors `_Thread_local Cpu cpu` (`tl.h:62`). `UnsafeCell`, not
    /// `RefCell`: see TODO 1 — re-entrant dispatch must share the CPU
    /// exactly as the plain C global does.
    pub static CPU: UnsafeCell<Cpu> = UnsafeCell::new(Cpu::new());
    /// Mirrors C `g_fault_jb` (`memory.c:11`, `tl.h:40`); see TODO 2.
    static FAULT_JB: UnsafeCell<SigJmpBuf> = UnsafeCell::new(SigJmpBuf::zeroed());
    /// Mirrors C `g_fault_armed` (`memory.c:11`, `tl.h:41`):
    /// `volatile sig_atomic_t`, modelled as `Cell<c_int>`.
    static FAULT_ARMED: Cell<c_int> = Cell::new(0);
}

/// Raw pointer to this thread's CPU (the C `cpu` global). The caller
/// owns the borrow discipline, exactly as C code does with the plain
/// thread-local: valid for the current thread until it exits.
pub fn cpu_ptr() -> *mut Cpu {
    CPU.with(|c| c.get())
}

/// `g_trace_imports` (`tl.h:38`, owned by memory.c): when set, the
/// dispatch paths emit their `tl-run:` trace lines to stderr.
fn trace_imports() -> bool {
    // SAFETY: plain C bool read; a stale value only affects diagnostics.
    unsafe { ptr::addr_of!(g_trace_imports).read() }
}

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// Opaque sigjmp_buf storage. Over-allocated for Darwin arm64
/// (`int[49]` = 196 bytes), following slice 20.
#[repr(C, align(8))]
pub struct SigJmpBuf {
    words: [u64; 32],
}

impl SigJmpBuf {
    const fn zeroed() -> Self {
        SigJmpBuf { words: [0; 32] }
    }
}

fn fault_jb_ptr() -> *mut SigJmpBuf {
    FAULT_JB.with(|b| b.get())
}

extern "C" {
    /// `tl.h:38` (memory.c): trace flag gating the dispatch traces.
    pub static mut g_trace_imports: bool;

    /// `memory.c` — "is `[addr, addr+size)` inside one guest region?"
    pub fn in_regions(addr: u64, size: u64) -> bool;
    /// `memory.c` — guest memory read of `size` bytes (1 here).
    pub fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `memory.c:181` — conditional PAC strip (slice 54).
    pub fn strip_pac_impl(a: u64) -> u64;
    /// `tl.h:28-29` — GP host call: six register args plus an
    /// optional stack array (`stack_args` may be null, `n_stack` 0).
    pub fn tl_host_call(
        func: *mut c_void,
        a0: c_long,
        a1: c_long,
        a2: c_long,
        a3: c_long,
        a4: c_long,
        a5: c_long,
        stack_args: *mut u64,
        n_stack: c_long,
    ) -> c_long;
    /// `tl.h:30-32` — GP+FP host call. `fp_bits`/`fp_out` are C
    /// `unsigned __int128 *`; see TODO 4 on the `u128` spelling.
    pub fn tl_host_call_fp(
        func: *mut c_void,
        a0: c_long,
        a1: c_long,
        a2: c_long,
        a3: c_long,
        a4: c_long,
        a5: c_long,
        fp_bits: *mut u128,
        nfp: c_long,
        stack_args: *mut u64,
        n_stack: c_long,
        fp_out: *mut u128,
    ) -> c_long;
    /// libc `sigsetjmp` (hostcall.c:159, `savemask = 1`).
    pub fn sigsetjmp(env: *mut SigJmpBuf, savemask: c_int) -> c_int;
}

// ---------------------------------------------------------------------------
// Return-to-caller and trace formatting
// ---------------------------------------------------------------------------

/// Port of the inline `strip_pac` (`tl.h:58`): forwards to
/// `strip_pac_impl`.
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    // SAFETY: plain integer argument, as in C.
    unsafe { strip_pac_impl(a) }
}

/// The repeated C idiom `cpu.pc = strip_pac(cpu.x[30])` that ends
/// every handled intercept. `x30` is the guest link register.
pub fn finish(cpu: &mut Cpu) {
    let lr = cpu.x[30];
    cpu.pc = strip_pac(lr);
}

/// C `printf("%#llx", v)` rendering: `0` for zero, `0x…` lowercase
/// otherwise (the `#` flag prefixes only non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

// ---------------------------------------------------------------------------
// guest_stack_slot (hostcall.c:155-162)
// ---------------------------------------------------------------------------

/// Address of guest stack slot `idx`: `sp + (uint64_t)idx * 8`,
/// wrapping exactly as C unsigned arithmetic does.
pub const fn guest_stack_slot_addr(sp: u64, idx: u64) -> u64 {
    sp.wrapping_add(idx.wrapping_mul(8))
}

/// Port of `guest_stack_slot` (`hostcall.c:155-162`): 0 when the
/// slot address is outside guest regions, 0 on a fault during the
/// 8-byte copy, otherwise the slot's value.
///
/// Preserved quirk: on the fault path C returns 0 from inside the
/// `sigsetjmp` branch *without* clearing `g_fault_armed` (the disarm
/// store is only reached after a successful copy). The next call
/// re-establishes the jump buffer and re-arms, so the stale flag is
/// observable only to a fault arriving outside any guarded copy in
/// between — that is C's behaviour and is kept here.
pub fn guest_stack_slot(sp: u64, idx: u64) -> u64 {
    let addr = guest_stack_slot_addr(sp, idx);
    // SAFETY: plain integers, as in C.
    if !unsafe { in_regions(addr, 8) } {
        return 0;
    }
    let jb = fault_jb_ptr();
    let mut v: u64 = 0;
    // SAFETY: jb is the thread-local SigJmpBuf; sigsetjmp either
    // returns 0 here or via siglongjmp from the fault handler.
    // `addr` is not modified after this call and `v` is never read
    // on the jumped path, so both survive the longjmp as C requires.
    let jumped = unsafe { sigsetjmp(jb, 1) };
    if jumped != 0 {
        return 0; // C: return without disarming (see doc comment)
    }
    FAULT_ARMED.with(|f| f.set(1));
    // SAFETY: the range is inside registered guest regions per the
    // check above; `v` is a live local. As in C, the raw guest
    // address is handed to memcpy.
    unsafe { ptr::copy_nonoverlapping(addr as *const u8, std::ptr::addr_of_mut!(v).cast::<u8>(), 8) };
    FAULT_ARMED.with(|f| f.set(0));
    v
}

// ---------------------------------------------------------------------------
// variadic_fixed (hostcall.c:7-17)
// ---------------------------------------------------------------------------

/// The `variadic_fixed` table (`hostcall.c:8-14`), verbatim: name
/// and number of fixed (non-variadic) arguments. Note `printf_chk`
/// and `__printf_chk` count their flag argument, hence 5.
pub const VARIADIC_FIXED: &[(&str, c_int)] = &[
    ("printf", 1),
    ("fprintf", 2),
    ("sprintf", 2),
    ("snprintf", 3),
    ("dprintf", 2),
    ("scanf", 1),
    ("fscanf", 2),
    ("sscanf", 2),
    ("syslog", 2),
    ("open", 2),
    ("openat", 3),
    ("execl", 1),
    ("execle", 1),
    ("execlp", 1),
    ("fcntl", 2),
    ("ioctl", 3),
    ("err", 2),
    ("warn", 1),
    ("errx", 2),
    ("warnx", 1),
    ("printf_chk", 5),
    ("__printf_chk", 5),
    ("wprintf", 1),
    ("fwprintf", 2),
    ("swprintf", 3),
];

/// Port of `variadic_fixed` (`hostcall.c:7-17`): `Some((table_name,
/// fixed))` on a hit — C returns `T[i].n` and writes `T[i].f` —
/// `None` otherwise. Callers in C use only `fixed`; the canonical
/// table name is kept for parity and testing.
pub fn variadic_fixed(name: &str) -> Option<(&'static str, c_int)> {
    for &(n, f) in VARIADIC_FIXED {
        if n == name {
            return Some((n, f));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// math_fp_nargs (hostcall.c:146-154)
// ---------------------------------------------------------------------------

/// One-FP-arg math functions (`hostcall.c:147`, first list).
/// Preserved absences: no `exp2f`, `log2f`, `log10f`.
pub const MATH_FP_ONE_ARG: &[&str] = &[
    "fabs", "sqrt", "cbrt", "exp", "exp2", "log", "log2", "log10", "sin", "cos",
    "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh", "floor", "ceil",
    "round", "trunc", "rint", "nearbyint", "erf", "tgamma", "expm1", "log1p",
    "fabsf", "sqrtf", "expf", "logf", "sinf", "cosf", "tanf", "asinf", "acosf",
    "atanf", "sinhf", "coshf", "tanhf", "floorf", "ceilf", "roundf", "truncf",
    "rintf", "erff",
];

/// Two-FP-arg math functions (`hostcall.c:148`, second list).
pub const MATH_FP_TWO_ARGS: &[&str] = &[
    "pow", "fmod", "hypot", "atan2", "copysign", "remainder", "fmax", "fmin",
    "fdim", "nextafter", "powf", "fmodf", "hypotf", "atan2f", "copysignf",
    "fmaxf", "fminf",
];

/// Port of `math_fp_nargs` (`hostcall.c:146-154`): 3 for
/// `fma`/`fmaf` (checked first, as in C), 1 or 2 by list membership,
/// 1 for `ldexp`/`scalbn` (the second argument is a GP int passed in
/// `x1`), 0 for everything else.
pub fn math_fp_nargs(name: &str) -> c_int {
    if name == "fma" || name == "fmaf" {
        return 3;
    }
    if MATH_FP_ONE_ARG.contains(&name) {
        return 1;
    }
    if MATH_FP_TWO_ARGS.contains(&name) {
        return 2;
    }
    if name == "ldexp" || name == "scalbn" {
        return 1; /* + 1 GP int arg */
    }
    0
}

// ---------------------------------------------------------------------------
// Generic GP marshaling (hostcall.c:2174-2193, pure core)
// ---------------------------------------------------------------------------

/// Staged arguments for one generic `tl_host_call`: the six register
/// arguments, the stack staging buffer, and its count. `ns` is
/// always `GENERIC_STACK_SLOTS` (8) on the generic path — both the
/// variadic and non-variadic C branches set `sargs = sbuf; ns = 8`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GenericArgs {
    pub a: [u64; 6],
    pub sbuf: [u64; GENERIC_SBUF_LEN],
    pub ns: c_long,
}

/// Pure core of the generic staging (`hostcall.c:2174-2188`), with
/// the guest-stack read injected as `slot` (slot index -> value) so
/// the staging arithmetic is exercisable without guest memory.
/// `fixed` is the `variadic_fixed` count when the callee is
/// variadic, `None` otherwise.
///
/// - Variadic: `a[fixed..6] = slot[0..6-fixed)`, then
///   `sbuf[0..8] = slot[rem..rem+8]` with `rem = max(6-fixed, 0)`
///   (C clamps `rem` at 0 for `fixed > 6`; the table never does
///   this, but the clamp is preserved). Precondition, as at the C
///   call site: `fixed >= 0` when present.
/// - Non-variadic: `a` is `cpu.x[0..6]` untouched and
///   `sbuf[0..8] = slot[0..8]` (the 7th-and-later arguments live at
///   `[sp]` on the guest stack).
/// - `sbuf` beyond slot 8 stays zero, as in C (`sbuf[16] = {0}`).
pub fn build_generic_args_fixed(
    cpu: &Cpu,
    fixed: Option<c_int>,
    slot: &dyn Fn(usize) -> u64,
) -> GenericArgs {
    debug_assert!(fixed.map_or(true, |f| f >= 0));
    let mut a = [0u64; 6];
    a.copy_from_slice(&cpu.x[0..6]);
    let mut sbuf = [0u64; GENERIC_SBUF_LEN];
    match fixed {
        Some(fixed) => {
            let mut i = fixed as i64;
            while i < 6 {
                a[i as usize] = slot((i - fixed as i64) as usize);
                i += 1;
            }
            let rem = (6 - fixed as i64).max(0) as usize;
            for k in 0..GENERIC_STACK_SLOTS {
                sbuf[k] = slot(rem + k);
            }
        }
        None => {
            for k in 0..GENERIC_STACK_SLOTS {
                sbuf[k] = slot(k);
            }
        }
    }
    GenericArgs {
        a,
        sbuf,
        ns: GENERIC_STACK_SLOTS as c_long,
    }
}

/// `build_generic_args_fixed` with the fixed count resolved from
/// `name` by `variadic_fixed` (the `hostcall.c:2177` test).
pub fn build_generic_args(cpu: &Cpu, name: &str, slot: &dyn Fn(usize) -> u64) -> GenericArgs {
    let fixed = variadic_fixed(name).map(|(_, f)| f);
    build_generic_args_fixed(cpu, fixed, slot)
}

/// The generic call path (`hostcall.c:2174-2193`): stage via
/// `build_generic_args` over the real `guest_stack_slot`, trace,
/// call `tl_host_call`, then `x0 = (uint64_t)r` and
/// `pc = strip_pac(ret_pc)` with `ret_pc` saved before the call.
/// The variadic trace line (`:2183`) precedes the generic one
/// (`:2190`), as in C.
fn generic_host_call(cpu: &mut Cpu, name: &str, func: *mut c_void) {
    let sp = cpu.sp;
    let fixed = variadic_fixed(name).map(|(_, f)| f);
    let slot = |idx: usize| guest_stack_slot(sp, idx as u64);
    let mut args = build_generic_args_fixed(cpu, fixed, &slot);
    let ret_pc = cpu.x[30];
    if trace_imports() {
        if let Some(fixed) = fixed {
            eprintln!(
                "tl-run: variadic host call {} fixed={} args0={} stack0={}",
                name,
                fixed,
                c_hex(args.a[0]),
                c_hex(args.sbuf[0])
            );
        }
        eprintln!(
            "tl-run: call {}({},{},{},{}) -> ret {}",
            name,
            c_hex(args.a[0]),
            c_hex(args.a[1]),
            c_hex(args.a[2]),
            c_hex(args.a[3]),
            c_hex(ret_pc)
        );
    }
    // SAFETY: `func` is the resolved host/import pointer handed to
    // dispatch exactly as in C; `sbuf` outlives the call.
    let r = unsafe {
        tl_host_call(
            func,
            args.a[0] as c_long,
            args.a[1] as c_long,
            args.a[2] as c_long,
            args.a[3] as c_long,
            args.a[4] as c_long,
            args.a[5] as c_long,
            args.sbuf.as_mut_ptr(),
            args.ns,
        )
    };
    cpu.x[0] = r as u64;
    cpu.pc = strip_pac(ret_pc);
}

// ---------------------------------------------------------------------------
// FP math path (hostcall.c:2087-2097)
// ---------------------------------------------------------------------------

/// Port of the `math_fp_nargs` intercept (`hostcall.c:2087-2097`):
/// FP inputs are the low limbs `cpu.v[i][0]` widened to `u128`; the
/// stack array aliases the guest stack at `sp` (8 slots) when
/// `in_regions(sp, 64)`, else null/`0`; the `u128` output overwrites
/// `cpu.v[0]` wholesale (both limbs, `memcpy(cpu.v[0], &out, 16)`)
/// and `x0` additionally receives the `long` return. Returns
/// `false` (fallthrough) when `math_fp_nargs(name) == 0`.
pub fn try_math_fp_path(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let mnfp = math_fp_nargs(name);
    if mnfp == 0 {
        return false;
    }
    let mut fp = [0u128; FP_REGS];
    for i in 0..mnfp as usize {
        fp[i] = cpu.v[i][0] as u128;
    }
    // SAFETY: plain integer query, as in C.
    let (sargs, ns): (*mut u64, c_long) = if unsafe { in_regions(cpu.sp, 64) } {
        (cpu.sp as *mut u64, 8)
    } else {
        (ptr::null_mut(), 0)
    };
    let mut out: u128 = 0;
    if trace_imports() {
        eprintln!("tl-run: FP host call {} nfp={}", name, mnfp);
    }
    // SAFETY: `func` as in C; `fp`/`out` are live locals for the
    // call; `sargs` aliases the guest stack exactly as C passes
    // `(uint64_t *)(uintptr_t)cpu.sp`.
    let r = unsafe {
        tl_host_call_fp(
            func,
            cpu.x[0] as c_long,
            cpu.x[1] as c_long,
            cpu.x[2] as c_long,
            cpu.x[3] as c_long,
            cpu.x[4] as c_long,
            cpu.x[5] as c_long,
            fp.as_mut_ptr(),
            mnfp as c_long,
            sargs,
            ns,
            &mut out,
        )
    };
    cpu.x[0] = r as u64;
    cpu.v[0] = [out as u64, (out >> 64) as u64];
    finish(cpu);
    true
}

// ---------------------------------------------------------------------------
// FP-aware variadic printf marshaling (hostcall.c:163-219)
// ---------------------------------------------------------------------------

/// Byte at `i` in the format buffer, or the C NUL terminator past
/// the end (`fmt[fi] = 0`): reads beyond the copied bytes see 0.
fn fmt_byte(fmt: &[u8], i: usize) -> u8 {
    fmt.get(i).copied().unwrap_or(0)
}

fn fmt_in(set: &[u8], b: u8) -> bool {
    set.contains(&b)
}

/// First scan of `try_printf_fp` (`hostcall.c:171-189`): true iff
/// the format contains a float conversion and no conversion is
/// positional (`$` after width or precision) or an `%Lf` long-double
/// conversion. `%%` is an escaped percent, not a conversion.
pub fn printf_format_scan_has_float(fmt: &[u8]) -> bool {
    let mut hasf = false;
    let mut i = 0usize;
    while fmt_byte(fmt, i) != 0 {
        if fmt_byte(fmt, i) != b'%' {
            i += 1;
            continue;
        }
        if fmt_byte(fmt, i + 1) == b'%' {
            i += 2; // C: `i++` in the body, then the loop's `i++`
            continue;
        }
        let mut j = i + 1;
        let mut bad = false;
        let mut is_l = false;
        while fmt_byte(fmt, j) != 0 && fmt_in(b"-+ #0'", fmt_byte(fmt, j)) {
            j += 1;
        }
        if fmt_byte(fmt, j) == b'*' {
            j += 1;
        } else {
            while fmt_byte(fmt, j).is_ascii_digit() {
                j += 1;
            }
        }
        if fmt_byte(fmt, j) == b'$' {
            bad = true;
        }
        if fmt_byte(fmt, j) == b'.' {
            j += 1;
            if fmt_byte(fmt, j) == b'*' {
                j += 1;
            } else {
                while fmt_byte(fmt, j).is_ascii_digit() {
                    j += 1;
                }
            }
            if fmt_byte(fmt, j) == b'$' {
                bad = true;
            }
        }
        while fmt_byte(fmt, j) != 0 && fmt_in(b"hljzt", fmt_byte(fmt, j)) {
            j += 1;
        }
        if fmt_byte(fmt, j) == b'L' {
            is_l = true;
            j += 1;
        }
        let c = fmt_byte(fmt, j);
        if bad {
            return false;
        }
        if c != 0 && fmt_in(b"fFeEgGaA", c) {
            if is_l {
                return false;
            }
            hasf = true;
        }
        if c == 0 {
            break;
        }
        i = j + 1; // C: `i = j`, then the loop's `i++`
    }
    hasf
}

/// The `GP_OR_STACK` macro (`hostcall.c:194`): into the next GP
/// register slot while any remain, else into the stack buffer while
/// it has room, else dropped (the slot counter in the caller has
/// already advanced, exactly as the macro's argument evaluation
/// `slot++` does in C).
fn gp_or_stack(gp: &mut [u64; 6], ngp: &mut usize, sbuf: &mut [u64; 16], ns: &mut usize, v: u64) {
    if *ngp < 6 {
        gp[*ngp] = v;
        *ngp += 1;
    } else if *ns < 16 {
        sbuf[*ns] = v;
        *ns += 1;
    }
}

/// Port of `try_printf_fp` (`hostcall.c:163-219`): for the
/// `printf` family with `1 <= fixed <= 3` and a format containing a
/// (non-positional, non-`%Lf`) float conversion, restage the
/// variadic arguments from the guest stack — GP-or-stack for `*`
/// width/precision and integer conversions, FP registers (then
/// stack) for float conversions, all drawing sequentially from
/// guest stack slots `0, 1, 2, …` — and call `tl_host_call_fp`.
/// Returns `false` without touching the CPU when the family, the
/// fixed count, the format pointer, or the scan disqualify it.
pub fn try_printf_fp(cpu: &mut Cpu, name: &str, func: *mut c_void, fixed: c_int) -> bool {
    let fam = ["printf", "fprintf", "sprintf", "snprintf", "dprintf"];
    if !fam.contains(&name) || !(1..=PRINTF_FP_MAX_FIXED).contains(&fixed) {
        return false;
    }
    let fmtptr = cpu.x[(fixed - 1) as usize];
    if fmtptr == 0 {
        return false;
    }
    // C: up to 2000 bytes into `char fmt[2048]`, NUL counted, then a
    // terminator written at `fmt[fi]`. `fmt_byte` supplies that
    // terminator past the end, so no explicit append is needed.
    let mut fmt: Vec<u8> = Vec::with_capacity(2048);
    for off in 0..PRINTF_FMT_MAX_READ {
        // SAFETY: plain integer read, as in C (`rd_mem(fmtptr+i, 1)`).
        let b = unsafe { rd_mem(fmtptr.wrapping_add(off), 1) } as u8;
        fmt.push(b);
        if b == 0 {
            break;
        }
    }
    if !printf_format_scan_has_float(&fmt) {
        return false;
    }

    let mut gp = [0u64; 6];
    for i in 0..(fixed as usize).min(6) {
        gp[i] = cpu.x[i];
    }
    let mut ngp = fixed as usize;
    let mut nfp = 0usize;
    let mut ns = 0usize;
    let mut slot_idx = 0usize;
    let mut fp = [0u128; FP_REGS];
    let mut sbuf = [0u64; 16];
    let sp = cpu.sp;

    // Second scan (`hostcall.c:195-213`): assign each conversion.
    let mut i = 0usize;
    while fmt_byte(&fmt, i) != 0 {
        if fmt_byte(&fmt, i) != b'%' {
            i += 1;
            continue;
        }
        if fmt_byte(&fmt, i + 1) == b'%' {
            i += 2;
            continue;
        }
        let mut j = i + 1;
        while fmt_byte(&fmt, j) != 0 && fmt_in(b"-+ #0'", fmt_byte(&fmt, j)) {
            j += 1;
        }
        if fmt_byte(&fmt, j) == b'*' {
            let v = guest_stack_slot(sp, slot_idx as u64);
            slot_idx += 1;
            gp_or_stack(&mut gp, &mut ngp, &mut sbuf, &mut ns, v);
            j += 1;
        } else {
            while fmt_byte(&fmt, j).is_ascii_digit() {
                j += 1;
            }
        }
        if fmt_byte(&fmt, j) == b'.' {
            j += 1;
            if fmt_byte(&fmt, j) == b'*' {
                let v = guest_stack_slot(sp, slot_idx as u64);
                slot_idx += 1;
                gp_or_stack(&mut gp, &mut ngp, &mut sbuf, &mut ns, v);
                j += 1;
            } else {
                while fmt_byte(&fmt, j).is_ascii_digit() {
                    j += 1;
                }
            }
        }
        while fmt_byte(&fmt, j) != 0 && fmt_in(b"hljzt", fmt_byte(&fmt, j)) {
            j += 1;
        }
        if fmt_byte(&fmt, j) == b'L' {
            j += 1;
        }
        let c = fmt_byte(&fmt, j);
        if c == 0 {
            break;
        }
        if fmt_in(b"fFeEgGaA", c) {
            let v = guest_stack_slot(sp, slot_idx as u64);
            slot_idx += 1;
            if nfp < FP_REGS {
                fp[nfp] = v as u128;
                nfp += 1;
            } else if ns < 16 {
                sbuf[ns] = v;
                ns += 1;
            }
        } else if fmt_in(b"diouxXcspn", c) {
            let v = guest_stack_slot(sp, slot_idx as u64);
            slot_idx += 1;
            gp_or_stack(&mut gp, &mut ngp, &mut sbuf, &mut ns, v);
        }
        i = j + 1; // C: `i = j`, then the loop's `i++`
    }

    if trace_imports() {
        eprintln!(
            "tl-run: FP variadic host call {} nfp={} ns={}",
            name, nfp, ns
        );
    }
    // SAFETY: `func` as in C; `gp`/`fp`/`sbuf` are live locals for
    // the call; `fp_out` is null, as in C.
    let r = unsafe {
        tl_host_call_fp(
            func,
            gp[0] as c_long,
            gp[1] as c_long,
            gp[2] as c_long,
            gp[3] as c_long,
            gp[4] as c_long,
            gp[5] as c_long,
            fp.as_mut_ptr(),
            nfp as c_long,
            sbuf.as_mut_ptr(),
            ns as c_long,
            ptr::null_mut(),
        )
    };
    cpu.x[0] = r as u64;
    finish(cpu);
    true
}

// ---------------------------------------------------------------------------
// Name helpers shared by the intercept stubs
// ---------------------------------------------------------------------------

/// `name + (name[0] == '_' ? 1 : 0)` (`hostcall.c:1637` and kin):
/// strip at most one leading underscore. (Empty names cannot occur
/// from a C string: `name[0]` is the NUL terminator there.)
pub fn strip_one_leading_underscore(name: &str) -> &str {
    name.strip_prefix('_').unwrap_or(name)
}

/// Substring marker of the filesystem path block
/// (`strstr(name, "__fs10filesystem")`, `hostcall.c:2099`).
pub const FILESYSTEM_PATH_MARKER: &str = "__fs10filesystem";
/// Substring marker of the `basic_string` member wrapper
/// (`hostcall.c:2156`).
pub const BASIC_STRING_MARKER: &str = "12basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE";

pub fn is_filesystem_path_name(name: &str) -> bool {
    name.contains(FILESYSTEM_PATH_MARKER)
}

pub fn is_basic_string_member_name(name: &str) -> bool {
    name.contains(BASIC_STRING_MARKER)
}

/// The sret table (`hostcall.c:2135-2141`), verbatim: mangled name
/// and result size. Every entry returns a 24-byte `basic_string` by
/// sret (arm64 `x8`, SysV hidden first arg).
pub const SRET_TABLE: &[(&str, usize)] = &[
    ("_ZNSt3__19to_stringEj", 24),
    ("_ZNSt3__19to_stringEi", 24),
    ("_ZNSt3__19to_stringEl", 24),
    ("_ZNSt3__19to_stringEm", 24),
    ("_ZNSt3__19to_stringEx", 24),
    ("_ZNSt3__19to_stringEy", 24),
    (
        "_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6substrEmm",
        24,
    ),
    (
        "_ZNKSt3__115basic_stringbufIcNS_11char_traitsIcEENS_9allocatorIcEEE3strEv",
        24,
    ),
    ("_ZNKSt3__110error_code7messageEv", 24),
];

/// Table lookup from `hostcall.c:2142` (`strcmp` against each entry).
pub fn sret_table_lookup(name: &str) -> Option<usize> {
    SRET_TABLE
        .iter()
        .find(|&&(n, _)| n == name)
        .map(|&(_, sz)| sz)
}

// ---------------------------------------------------------------------------
// Specialized intercept stubs (bodies ported by their own slices)
// ---------------------------------------------------------------------------
//
// Each stub preserves its C name guard and ordering position in
// `dispatch_host_call` and returns `false` (fallthrough) until its
// body lands. The doc comment on each stub is the contract its
// implementing slice must satisfy, including which C paths return
// `true` (handled: `x0`/`pc` already set via `finish`) and which
// fall through to the next check.

/// TODO(other slice — GCD blocks): port `hostcall.c:1636-1675`
/// (helpers `:1609-1633`). Guard: `bn` is `name` minus one leading
/// `_`; matches `_Block_copy`/`Block_copy`, `_Block_release`/
/// `Block_release`, `dispatch_async`, `dispatch_sync`,
/// `dispatch_once`, `dispatch_after`. Body contract: copy/release
/// act only when `guest_block_invoke(x0)` succeeds (copy: `x0`
/// unchanged; release: `x0 = 0`); async/sync dispatch the guest
/// block at `x1` through `dispatch_*_f` + `tl_block_trampoline`
/// when `guest_block_invoke(x1)` succeeds (dropping the block with
/// `x0 = 0` if the `_f` symbol is unavailable); once discards the
/// call result and leaves `x0` untouched; after uses the block at
/// `x2` and sets `x0 = 0`. Non-guest-block arguments fall through.
pub fn try_gcd_blocks(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    let bn = strip_one_leading_underscore(name);
    if matches!(
        bn,
        "_Block_copy"
            | "Block_copy"
            | "_Block_release"
            | "Block_release"
            | "dispatch_async"
            | "dispatch_sync"
            | "dispatch_once"
            | "dispatch_after"
    ) {
        // TODO: specialized body (see doc comment). Must return
        // true only on the C handed paths; otherwise fall through.
    }
    false
}

/// TODO(other slice — dyld/executable path): port
/// `hostcall.c:1676-1682`. Guard: `NSGetExecutablePath` or
/// `_NSGetExecutablePath`. Body: copy `g_guest_exec_path` into the
/// guest buffer at `x0` when `*x1` (u32) fits `need`, else report
/// `need` through `x1` and return `-1`; either way handled.
pub fn try_ns_get_executable_path(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(name, "NSGetExecutablePath" | "_NSGetExecutablePath") {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — dyld/executable path): port
/// `hostcall.c:1683-1686`. Guard: `dyld_get_image_name` or
/// `_dyld_get_image_name`. Body: `x0 = (x0 == 0 && exec path) ?
/// exec path : 0`; always handled.
pub fn try_dyld_get_image_name(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(name, "dyld_get_image_name" | "_dyld_get_image_name") {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — dyld/executable path): port
/// `hostcall.c:1687-1690`. Guard: `dyld_get_image_header` or
/// `_dyld_get_image_header`. Body: `x0 = (x0 == 0) ?
/// g_guest_image_actual : 0`; always handled.
pub fn try_dyld_get_image_header(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(name, "dyld_get_image_header" | "_dyld_get_image_header") {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — dyld/executable path): port
/// `hostcall.c:1691-1694`. Guard: `dyld_get_image_vmaddr_slide` or
/// `_dyld_get_image_vmaddr_slide`. Body: `x0 = (x0 == 0) ? g_slide
/// : 0`; always handled.
pub fn try_dyld_get_image_vmaddr_slide(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(
        name,
        "dyld_get_image_vmaddr_slide" | "_dyld_get_image_vmaddr_slide"
    ) {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — dyld/executable path): port
/// `hostcall.c:1695-1698`. Guard: `dyld_image_count` or
/// `_dyld_image_count`. Body: `x0 = 1 + g_dep_images_count`;
/// always handled.
pub fn try_dyld_image_count(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(name, "dyld_image_count" | "_dyld_image_count") {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — dyld/executable path): port
/// `hostcall.c:1699-1707`. Guard: `proc_pidpath` (no `_` spelling).
/// Body acts only when `(i32)x0 == getpid()` and an executable path
/// exists, writing it to the `x1`/`x2` buffer and returning its
/// length or `-1`; otherwise falls through to the generic call.
pub fn try_proc_pidpath(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if name == "proc_pidpath" {
        // TODO: specialized body (see doc comment).
    }
    false
}

/// TODO(other slice — dyld/executable path): port
/// `hostcall.c:1708-1728`. Guard: `sysctlbyname`. Body reads the
/// guest name at `x0` (up to 120 bytes) and handles only the
/// recognized `hw.*` kinds (1 = string, 2 = i32, 4 = ENOENT for
/// SSE/AVX/`machdep.cpu.`/`kern.crypto.` queries), including the
/// null-buffer size query and the ENOMEM short-buffer path;
/// unrecognized names fall through to the generic host call.
pub fn try_sysctlbyname(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if name == "sysctlbyname" {
        // TODO: specialized body (see doc comment).
    }
    false
}

/// TODO(other slice — TLS): port `hostcall.c:1729-1739`. Guards:
/// `_tlv_bootstrap`/`tlv_bootstrap` (call the TLS bootstrap impl
/// with `x0`) and `__tlv_atexit`/`_tlv_atexit`/
/// `__cxa_thread_atexit`/`_cxa_thread_atexit` (append `{x0, x1}` to
/// the thread-local destructor list). Both always handled.
pub fn try_tlv_family(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(
        name,
        "_tlv_bootstrap"
            | "tlv_bootstrap"
            | "__tlv_atexit"
            | "_tlv_atexit"
            | "__cxa_thread_atexit"
            | "_cxa_thread_atexit"
    ) {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — once): port `hostcall.c:1740-1775`. Guards:
/// `__call_once` (shadow table keyed by control word, runs the
/// function at `x1` with arg `x2` once) and `pthread_once` (shadow
/// table plus re-entrant depth counter, runs the routine at `x1`).
/// A guest control word already reading 2 counts as done. Both
/// always handled and never write guest control memory.
pub fn try_once_family(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(name, "__call_once" | "pthread_once") {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — sort/search): port `hostcall.c:1776-1791`.
/// Guards: `qsort` (stash the comparator from `x3` thread-locally,
/// host-`qsort` with the guest thunk) and `bsearch` (guest-side
/// binary search calling the comparator at `x4`). Both always
/// handled.
pub fn try_qsort_bsearch(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(name, "qsort" | "bsearch") {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — mmap family): port `hostcall.c:1792-1825`.
/// Guards: `mmap` (strip `PROT_EXEC`/`MAP_JIT`; `MAP_FIXED` must
/// not partially clobber a registered region — EINVAL — then host
/// call and `add_region` on success), `mprotect` (registry-only
/// success, host pages stay RW), `munmap` (host call, then
/// `remove_region_range` on success), `pthread_jit_write_protect_np`
/// (returns 1). All always handled.
pub fn try_mmap_family(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(
        name,
        "mmap" | "mprotect" | "munmap" | "pthread_jit_write_protect_np"
    ) {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — exit family): port `hostcall.c:1826-1835`.
/// Guards: `atexit`, `__cxa_atexit`, `__cxa_finalize` (handled,
/// `x0 = 0`); `exit` (drain atexit handlers, flush, `_exit(code)` —
/// never returns); `_exit`/`_Exit` (immediate `_exit` — never
/// returns). The diverging spellings must not fall through once
/// implemented.
pub fn try_exit_family(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(
        name,
        "atexit" | "__cxa_atexit" | "__cxa_finalize" | "exit" | "_exit" | "_Exit"
    ) {
        // TODO: specialized body (see doc comment).
    }
    false
}

/// TODO(other slice — ObjC messaging): port `hostcall.c:1836-1838`
/// (body: `try_msgsend` and its signature machinery elsewhere in
/// hostcall.c). Guard: `objc_msgSend`, `objc_msgSend_stret`,
/// `objc_msgSendSuper`, `objc_msgSendSuper_stret`. Handled only
/// when `try_msgsend(name, fn)` succeeds; otherwise falls through.
pub fn try_objc_msgsend_family(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(
        name,
        "objc_msgSend"
            | "objc_msgSend_stret"
            | "objc_msgSendSuper"
            | "objc_msgSendSuper_stret"
    ) {
        // TODO: specialized body (see doc comment).
    }
    false
}

/// TODO(other slice — pthread family): port `hostcall.c:1839-1878`.
/// Guards: `pthread_create` (guest thread entry on a fresh host
/// thread, attr ignored), `pthread_join`, `pthread_detach`,
/// `pthread_self`, `pthread_equal`, `pthread_exit` (exits the host
/// thread — never returns normally). All handled when matched.
pub fn try_pthread_family(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(
        name,
        "pthread_create"
            | "pthread_join"
            | "pthread_detach"
            | "pthread_self"
            | "pthread_equal"
            | "pthread_exit"
    ) {
        // TODO: specialized body (see doc comment).
    }
    false
}

/// TODO(other slice — readdir translation): port
/// `hostcall.c:1879-1911`. Guard: `readdir`. Body calls the host
/// function, detects a kernel-layout entry (name at offset 8),
/// and translates it into a reused `dirent64` buffer (name at 21);
/// a null host result is handled with `x0 = 0`, and a non-kernel
/// entry passes through unchanged.
pub fn try_readdir(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if name == "readdir" {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — ObjC property accessors): port
/// `hostcall.c:1913-1935`. Guard: name minus one leading `_`
/// starts with `objc_setProperty` or `objc_getProperty` (16-byte
/// `strncmp`). Body acts only when the receiver at `x0` looks like
/// a guest/mirror object: get reads the ivar at offset `x2`, set
/// stores `x2` at offset `x5` (`objc_setProperty`) or `x3`
/// (suffixed variants). Otherwise falls through.
pub fn try_objc_property_family(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    let pn = strip_one_leading_underscore(name);
    if pn.starts_with("objc_setProperty") || pn.starts_with("objc_getProperty") {
        // TODO: specialized body (see doc comment).
    }
    false
}

/// TODO(other slice — ObjC retain/release/weak): port
/// `hostcall.c:1936-1982`. Guards: the retain set (`objc_retain`,
/// `objc_autorelease`, `objc_claimAutoreleasedReturnValue`,
/// `objc_retainAutoreleaseReturnValue`,
/// `objc_retainAutoreleasedReturnValue`,
/// `objc_autoreleaseReturnValue`), `objc_release`,
/// `objc_storeStrong`, and the weak family (`objc_initWeak`,
/// `objc_storeWeak`, `objc_loadWeak`, `objc_loadWeakRetained`,
/// `objc_destroyWeak`, `objc_copyWeak`, `objc_moveWeak`), each
/// also matched with one leading `_`. Body: leak-model no-ops and
/// plain pointer weak slots, only for guest-like objects
/// (`guest_obj_like`); host objects fall through.
pub fn try_objc_retain_release_weak_family(
    cpu: &mut Cpu,
    name: &str,
    func: *mut c_void,
) -> bool {
    let _ = (cpu, func);
    let matched = matches!(
        name,
        "objc_retain"
            | "_objc_retain"
            | "objc_autorelease"
            | "_objc_autorelease"
            | "objc_claimAutoreleasedReturnValue"
            | "_objc_claimAutoreleasedReturnValue"
            | "objc_retainAutoreleaseReturnValue"
            | "_objc_retainAutoreleaseReturnValue"
            | "objc_retainAutoreleasedReturnValue"
            | "_objc_retainAutoreleasedReturnValue"
            | "objc_autoreleaseReturnValue"
            | "_objc_autoreleaseReturnValue"
            | "objc_release"
            | "_objc_release"
            | "objc_storeStrong"
            | "_objc_storeStrong"
            | "objc_initWeak"
            | "_objc_initWeak"
            | "objc_storeWeak"
            | "_objc_storeWeak"
            | "objc_loadWeak"
            | "_objc_loadWeak"
            | "objc_loadWeakRetained"
            | "_objc_loadWeakRetained"
            | "objc_destroyWeak"
            | "_objc_destroyWeak"
            | "objc_copyWeak"
            | "_objc_copyWeak"
            | "objc_moveWeak"
            | "_objc_moveWeak"
    );
    if matched {
        // TODO: specialized body (see doc comment).
    }
    false
}

/// TODO(other slice — ObjC allocation/class lookup): port
/// `hostcall.c:1983-2021`. Guards: `objc_alloc`/`_objc_alloc`/
/// `objc_alloc_init`/`_objc_alloc_init` (guest instance alloc,
/// plus guest `init` call for the `_init` spellings),
/// `object_create`/`class_createInstance` (and `_` spellings;
/// guest instance alloc), `_objc_getClass`/`objc_getClass`
/// (guest class registry lookup by the name at `x0`). The first
/// two act only for guest classes in regions; the last only on a
/// registry hit. All other cases fall through (host classes).
pub fn try_objc_alloc_family(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(
        name,
        "objc_alloc"
            | "_objc_alloc"
            | "objc_alloc_init"
            | "_objc_alloc_init"
            | "object_create"
            | "class_createInstance"
            | "_object_create"
            | "_class_createInstance"
            | "_objc_getClass"
            | "objc_getClass"
    ) {
        // TODO: specialized body (see doc comment).
    }
    false
}

/// TODO(other slice — dlopen family): port `hostcall.c:2022-2086`.
/// Guards: `dlopen` (SDL host redirect, guest-image load for
/// resolvable arm64 paths; falls through for the rest), `dlclose`
/// (handled only for guest images, refcount decremented, mapping
/// leaked), `dlerror` (always handled; returns and clears the
/// guest error buffer), `dlsym` (always handled: guest image,
/// main-image guest symbols, or `resolve_symbol`).
pub fn try_dl_family(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if matches!(name, "dlopen" | "dlclose" | "dlerror" | "dlsym") {
        // TODO: specialized body (see doc comment).
    }
    false
}

/// TODO(other slice — filesystem path wrapper): port
/// `hostcall.c:2099-2132` with the string-layout helpers at
/// `:1565-1608`. Guard: `name` contains `__fs10filesystem`
/// (`std::filesystem::path`; its leading `basic_string` converts
/// classic->alternate before the call and back after, with the
/// `ERKS` second-object conversion when `x1 != x0`). Sub-cases in
/// C order: sret `status`/`symlink_status` (8-byte result via a
/// host temp copied to `x8`), sret path/string accessors (32/24
/// bytes, converted at `x8`), and the plain call. Always handled
/// when matched. This block precedes the sret table in C.
pub fn try_filesystem_path_block(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if is_filesystem_path_name(name) {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — sret table): port `hostcall.c:2133-2155` with
/// the string-layout helpers at `:1565-1608`. Guard:
/// `sret_table_lookup(name)` hits (all sizes 24). Body: host temp
/// as hidden SysV first arg, `basic_string`-this conversion when
/// the name contains `basic_stringIc`, copy `sz` bytes back to the
/// guest `x8` sret pointer (alternate->classic when `sz == 24`),
/// `x0 = x8`. Always handled on a hit.
pub fn try_sret_table(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if sret_table_lookup(name).is_some() {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

/// TODO(other slice — basic_string member wrapper): port
/// `hostcall.c:2156-2173` with the string-layout helpers at
/// `:1565-1608`. Guard: `name` contains
/// `12basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE`.
/// Body: suffix after `EEE` selects ctor (`C…`: convert the
/// result back only), dtor (`D…`: convert in, no convert back),
/// or member (convert `x0`, plus `x1` for `ERKS` args, in and
/// back; `at(` reference results shift by one byte). Always
/// handled when matched.
pub fn try_basic_string_member_wrapper(cpu: &mut Cpu, name: &str, func: *mut c_void) -> bool {
    let _ = (cpu, func);
    if is_basic_string_member_name(name) {
        // TODO: specialized body (see doc comment). Always handled.
    }
    false
}

// ---------------------------------------------------------------------------
// host_call_dispatch (hostcall.c:1635-2194), skeleton + core paths
// ---------------------------------------------------------------------------

/// Port of `host_call_dispatch` (`hostcall.c:1635-2194`): the
/// intercept checks in C order, delegating each specialized body
/// to its named stub above, then the two fully-ported marshaling
/// paths (FP math, FP variadic printf), then the generic path.
/// `func` is the resolved host/import function pointer (C's `fn`).
///
/// Stub-phase note: every `try_*` stub currently returns `false`,
/// so names that C intercepts fall through to the FP/generic host
/// call until their bodies land (see the module TODOs). The
/// FP/generic behaviour for non-intercepted names is final.
pub fn dispatch_host_call(cpu: &mut Cpu, name: &str, func: *mut c_void) {
    // GCD blocks (`hostcall.c:1636-1675`).
    if try_gcd_blocks(cpu, name, func) {
        return;
    }
    // NSGetExecutablePath and the dyld spellings (`:1676-1698`).
    if try_ns_get_executable_path(cpu, name, func) {
        return;
    }
    if try_dyld_get_image_name(cpu, name, func) {
        return;
    }
    if try_dyld_get_image_header(cpu, name, func) {
        return;
    }
    if try_dyld_get_image_vmaddr_slide(cpu, name, func) {
        return;
    }
    if try_dyld_image_count(cpu, name, func) {
        return;
    }
    // proc_pidpath (`:1699`), then sysctlbyname (`:1708`).
    if try_proc_pidpath(cpu, name, func) {
        return;
    }
    if try_sysctlbyname(cpu, name, func) {
        return;
    }
    // TLS bootstrap/atexit (`:1729-1739`), once (`:1740-1775`),
    // qsort/bsearch (`:1776-1791`), mmap family (`:1792-1825`),
    // exit family (`:1826-1835`).
    if try_tlv_family(cpu, name, func) {
        return;
    }
    if try_once_family(cpu, name, func) {
        return;
    }
    if try_qsort_bsearch(cpu, name, func) {
        return;
    }
    if try_mmap_family(cpu, name, func) {
        return;
    }
    if try_exit_family(cpu, name, func) {
        return;
    }
    // objc_msgSend family (`:1836`), pthread family (`:1839-1878`),
    // readdir (`:1879`), ObjC property (`:1913`), retain/release/
    // weak (`:1936`), alloc/class lookup (`:1983-2021`), dl
    // family (`:2022-2086`).
    if try_objc_msgsend_family(cpu, name, func) {
        return;
    }
    if try_pthread_family(cpu, name, func) {
        return;
    }
    if try_readdir(cpu, name, func) {
        return;
    }
    if try_objc_property_family(cpu, name, func) {
        return;
    }
    if try_objc_retain_release_weak_family(cpu, name, func) {
        return;
    }
    if try_objc_alloc_family(cpu, name, func) {
        return;
    }
    if try_dl_family(cpu, name, func) {
        return;
    }
    // FP math path (`:2087-2097`), fully ported.
    if try_math_fp_path(cpu, name, func) {
        return;
    }
    // `{ int fx = -1; if (variadic_fixed(name, &fx) &&
    // try_printf_fp(name, fn, fx)) return; }` (`:2098`): the
    // short-circuit is preserved — `try_printf_fp` runs only on a
    // variadic-fixed hit.
    if let Some((_, fixed)) = variadic_fixed(name) {
        if try_printf_fp(cpu, name, func, fixed) {
            return;
        }
    }
    // Filesystem path block (`:2099`), then the sret table
    // (`:2133`), then the basic_string member wrapper (`:2156`) —
    // C order, see the module header note.
    if try_filesystem_path_block(cpu, name, func) {
        return;
    }
    if try_sret_table(cpu, name, func) {
        return;
    }
    if try_basic_string_member_wrapper(cpu, name, func) {
        return;
    }
    // Generic path (`:2174-2193`).
    generic_host_call(cpu, name, func);
}

/// C ABI entry point (`tl.h:88`, defined `hostcall.c:1635`):
/// dispatch against this thread's CPU. The name must be a
/// NUL-terminated C string, as the C `strcmp(name, …)` requires;
/// see TODO 5 on the UTF-8 conversion. Exported under C's symbol
/// name `host_call_dispatch`; the safe core is `dispatch_host_call`.
#[no_mangle]
pub extern "C" fn host_call_dispatch(name: *const c_char, func: *mut c_void) {
    let name_str: &str = if name.is_null() {
        ""
    } else {
        // SAFETY: caller guarantees a NUL-terminated string, as in C.
        unsafe { CStr::from_ptr(name) }.to_str().unwrap_or("")
    };
    // SAFETY: `cpu_ptr` is this thread's own TLS CPU; the mutable
    // borrow mirrors direct access to the C `cpu` global.
    let cpu = unsafe { &mut *cpu_ptr() };
    dispatch_host_call(cpu, name_str, func);
}

// ---------------------------------------------------------------------------
// Tests: pure marshaling cores. The extern-backed paths
// (`guest_stack_slot`'s fault guard, `try_printf_fp`, the FP/generic
// calls) are exercised at integration against the C runtime.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variadic_fixed_table_is_verbatim() {
        assert_eq!(VARIADIC_FIXED.len(), 25);
        assert_eq!(variadic_fixed("printf"), Some(("printf", 1)));
        assert_eq!(variadic_fixed("fprintf"), Some(("fprintf", 2)));
        assert_eq!(variadic_fixed("snprintf"), Some(("snprintf", 3)));
        assert_eq!(variadic_fixed("open"), Some(("open", 2)));
        assert_eq!(variadic_fixed("openat"), Some(("openat", 3)));
        assert_eq!(variadic_fixed("execlp"), Some(("execlp", 1)));
        assert_eq!(variadic_fixed("ioctl"), Some(("ioctl", 3)));
        assert_eq!(variadic_fixed("printf_chk"), Some(("printf_chk", 5)));
        assert_eq!(variadic_fixed("__printf_chk"), Some(("__printf_chk", 5)));
        assert_eq!(variadic_fixed("swprintf"), Some(("swprintf", 3)));
        // No leading-underscore stripping here (unlike the GCD
        // block): C `variadic_fixed` does plain strcmp.
        assert_eq!(variadic_fixed("_printf"), None);
        assert_eq!(variadic_fixed("puts"), None);
        assert_eq!(variadic_fixed(""), None);
    }

    #[test]
    fn math_fp_nargs_classification() {
        assert_eq!(math_fp_nargs("fma"), 3);
        assert_eq!(math_fp_nargs("fmaf"), 3);
        assert_eq!(math_fp_nargs("fabs"), 1);
        assert_eq!(math_fp_nargs("erff"), 1);
        assert_eq!(math_fp_nargs("pow"), 2);
        assert_eq!(math_fp_nargs("atan2f"), 2);
        // `ldexp`/`scalbn`: one FP arg plus one GP int arg (C comment).
        assert_eq!(math_fp_nargs("ldexp"), 1);
        assert_eq!(math_fp_nargs("scalbn"), 1);
        // Absences in C's lists are preserved, not "completed".
        assert_eq!(math_fp_nargs("exp2f"), 0);
        assert_eq!(math_fp_nargs("log2f"), 0);
        assert_eq!(math_fp_nargs("printf"), 0);
    }

    #[test]
    fn guest_stack_slot_addr_wraps_like_c() {
        assert_eq!(guest_stack_slot_addr(0x1000, 0), 0x1000);
        assert_eq!(guest_stack_slot_addr(0x1000, 3), 0x1018);
        assert_eq!(
            guest_stack_slot_addr(u64::MAX - 7, 2),
            8 // wraps past u64::MAX, as C unsigned arithmetic does
        );
    }

    fn cpu_with_x() -> Cpu {
        let mut cpu = Cpu::new();
        for i in 0..6 {
            cpu.x[i] = 0xA0 + i as u64;
        }
        cpu
    }

    #[test]
    fn generic_args_non_variadic_stage_stack_from_sp() {
        let cpu = cpu_with_x();
        let args = build_generic_args(&cpu, "memcpy", &|i: usize| 0x100 + i as u64);
        assert_eq!(&args.a, &[0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5]);
        assert_eq!(
            &args.sbuf[..8],
            &[0x100, 0x101, 0x102, 0x103, 0x104, 0x105, 0x106, 0x107]
        );
        assert_eq!(&args.sbuf[8..], &[0u64; 8]);
        assert_eq!(args.ns, 8);
    }

    #[test]
    fn generic_args_variadic_restages_from_stack_slots() {
        // printf, fixed=1: a[1..6] come from stack slots 0..5, then
        // sbuf[0..8] from slots rem=5 .. 5+8.
        let cpu = cpu_with_x();
        let args = build_generic_args(&cpu, "printf", &|i: usize| 0x100 + i as u64);
        assert_eq!(args.a, [0xA0, 0x100, 0x101, 0x102, 0x103, 0x104]);
        assert_eq!(
            &args.sbuf[..8],
            &[0x105, 0x106, 0x107, 0x108, 0x109, 0x10A, 0x10B, 0x10C]
        );
        assert_eq!(args.ns, 8);

        // open, fixed=2: a[2..6] from slots 0..4, sbuf from slot 4.
        let args = build_generic_args(&cpu, "open", &|i: usize| 0x100 + i as u64);
        assert_eq!(args.a, [0xA0, 0xA1, 0x100, 0x101, 0x102, 0x103]);
        assert_eq!(args.sbuf[0], 0x104);
    }

    #[test]
    fn generic_args_variadic_rem_clamps_at_zero() {
        // C: `rem = 6 - fixed; if (rem < 0) rem = 0;` — unreachable
        // from the table (max fixed 5) but preserved in the core.
        let cpu = cpu_with_x();
        let args = build_generic_args_fixed(&cpu, Some(8), &|i: usize| 0x100 + i as u64);
        assert_eq!(&args.a, &[0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5]);
        assert_eq!(args.sbuf[0], 0x100);
        assert_eq!(args.ns, 8);
    }

    #[test]
    fn printf_scan_finds_floats_and_rejects_positional_and_long_double() {
        assert!(printf_format_scan_has_float(b"%f\0"));
        assert!(printf_format_scan_has_float(b"%d %14.6g and %s\0"));
        assert!(printf_format_scan_has_float(b"%.*f\0"));
        assert!(!printf_format_scan_has_float(b"%d %s\0"));
        assert!(!printf_format_scan_has_float(b"%%f\0"), "escaped percent");
        assert!(!printf_format_scan_has_float(b"%2$f\0"), "positional width");
        assert!(!printf_format_scan_has_float(b"%1$.*f\0"), "positional star");
        assert!(!printf_format_scan_has_float(b"%Lf\0"), "long double");
        assert!(!printf_format_scan_has_float(b"plain\0"));
        assert!(!printf_format_scan_has_float(b"%"));
    }

    #[test]
    fn sret_table_lookup_matches_c() {
        assert_eq!(SRET_TABLE.len(), 9);
        assert_eq!(sret_table_lookup("_ZNSt3__19to_stringEj"), Some(24));
        assert_eq!(sret_table_lookup("_ZNSt3__19to_stringEy"), Some(24));
        assert_eq!(
            sret_table_lookup(
                "_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6substrEmm"
            ),
            Some(24)
        );
        assert_eq!(sret_table_lookup("_ZNSt3__19to_stringExx"), None);
        assert_eq!(sret_table_lookup("printf"), None);
    }

    #[test]
    fn intercept_markers_and_underscore_strip() {
        assert!(is_filesystem_path_name("_ZNSt3__110__fs10filesystem4pathC1Ev"));
        assert!(!is_filesystem_path_name("_ZNSt3__19to_stringEj"));
        assert!(is_basic_string_member_name(
            "_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6appendEPKc"
        ));
        assert!(!is_basic_string_member_name("printf"));
        assert_eq!(strip_one_leading_underscore("_Block_copy"), "Block_copy");
        assert_eq!(strip_one_leading_underscore("__Block_copy"), "_Block_copy");
        assert_eq!(strip_one_leading_underscore("Block_copy"), "Block_copy");
        assert_eq!(strip_one_leading_underscore(""), "");
    }

    #[test]
    fn stubs_report_fallthrough_until_bodies_land() {
        // Skeleton contract for this slice: specialized intercepts
        // are not yet ported, so every stub falls through (see the
        // module TODO 3). FP-math names are the exception and are
        // covered by `math_fp_nargs_classification` instead.
        let mut cpu = Cpu::new();
        let func = ptr::null_mut();
        assert!(!try_gcd_blocks(&mut cpu, "dispatch_async", func));
        assert!(!try_ns_get_executable_path(&mut cpu, "NSGetExecutablePath", func));
        assert!(!try_dyld_image_count(&mut cpu, "_dyld_image_count", func));
        assert!(!try_proc_pidpath(&mut cpu, "proc_pidpath", func));
        assert!(!try_sysctlbyname(&mut cpu, "sysctlbyname", func));
        assert!(!try_filesystem_path_block(
            &mut cpu,
            "_ZNSt3__110__fs10filesystem4pathC1Ev",
            func
        ));
        assert!(!try_sret_table(&mut cpu, "_ZNSt3__19to_stringEj", func));
        assert!(!try_basic_string_member_wrapper(
            &mut cpu,
            "_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6appendEPKc",
            func
        ));
        assert!(!try_dl_family(&mut cpu, "dlerror", func));
    }

    #[test]
    fn c_hex_matches_printf_hash_llx() {
        assert_eq!(c_hex(0), "0");
        assert_eq!(c_hex(0x1000), "0x1000");
        assert_eq!(c_hex(0xDEAD_BEEF), "0xdeadbeef");
    }
}
