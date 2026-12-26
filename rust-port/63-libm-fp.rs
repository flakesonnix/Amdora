//! Slice 63 — libm floating-point host calls: the `math_fp_nargs` name
//! table and the FP branch of host-call dispatch.
//!
//! C sources ported:
//! - `src/hostcall.c:146-154` — `math_fp_nargs(const char *n)`: exact
//!   `strcmp` classification into 3 (`fma`/`fmaf`), 1 (one-arg list),
//!   2 (two-arg list), 1 again for `ldexp`/`scalbn` (FP count only; the
//!   exponent is a GP int argument), else 0.
//! - `src/hostcall.c:2087-2097` — the `if (mnfp) { ... }` block inside
//!   `host_call_dispatch` (`hostcall.c:1635`): pack FP args from
//!   `cpu.v[i][0]`, pass GP args `cpu.x[0..6]` plus guest-stack args to
//!   `tl_host_call_fp`, write the GP return to `cpu.x[0]`, copy the full
//!   16-byte FP result into `cpu.v[0]`, set `pc = strip_pac(cpu.x[30])`.
//! - `src/tl.h:30-32` — `tl_host_call_fp` declaration; `src/tl.h:61`
//!   `Cpu` layout (`x[31]`, `sp`, `pc`, flags, `v[32][2]`).
//! - `src/host_call.s:46-106` — asm contract of `tl_host_call_fp`,
//!   referenced only: it stays assembly (see TODOs). It copies the
//!   stack args onto the host stack, loads `xmm0..7` unconditionally
//!   from the 8×`unsigned __int128` array, sets `rax = nfp` (SysV
//!   variadic FP count), calls `fn`, and stores `xmm0` to `*fp_out`
//!   when that pointer is non-NULL.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - Classification is exact-name only: `math_fp_nargs` itself does no
//!   leading-underscore stripping (`"_fabs"` → 0). Names reaching
//!   dispatch normally lost one `_` in `resolve_symbol`
//!   (`hostcall.c:73`), which caches stripped names.
//! - Check order is `fma`/`fmaf` (3) first, then the one-arg list, then
//!   the two-arg list, then `ldexp`/`scalbn` (1). The sets are disjoint,
//!   so the order is unobservable today, but it is kept as in C.
//! - The one-arg list has 46 entries and the two-arg list 17, including
//!   only some `f`-suffixed float versions. The gaps are preserved:
//!   e.g. `cbrtf`, `exp2f`, `log2f`, `log10f`, `expm1f`, `log1pf`,
//!   `tgammaf`, `nearbyintf`, `remainderf`, `fdimf`, `nextafterf`,
//!   `ldexpf`, `scalbnf` and all `l`-suffixed forms return 0 and fall
//!   through to the later generic dispatch paths in C.
//! - FP packing copies only the low lane: `fp[i] = cpu.v[i][0]`
//!   zero-extended to `u128`; `cpu.v[i][1]` is dropped and the remaining
//!   of the always-8-entry array stays zero (the asm reads all 8).
//!   No float widening/conversion happens for `f`-suffixed names.
//! - GP arguments are `cpu.x[0..6]` bit-for-bit (as `long`), including
//!   `ldexp`/`scalbn`'s exponent in `x[1]` and whatever GP registers
//!   hold for pure-FP functions.
//! - Stack args are not safe-copied: when `in_regions(cpu.sp, 64)`
//!   holds, the raw guest `sp` pointer is passed with `ns = 8` and the
//!   asm copies 8 qwords straight from guest memory; otherwise NULL/0.
//!   (Contrast the generic path's `guest_stack_slot` copies.)
//! - `fp_out` is always non-NULL here, so the full `xmm0` (16 bytes) is
//!   stored and `memcpy`d into both lanes of `cpu.v[0]`, even for
//!   float-returning names. `cpu.x[0]` is overwritten with the GP
//!   (`rax`) return regardless. `pc` reads `cpu.x[30]` after the call.
//!
//! Integration TODOs:
//! - Merge the locally defined `Cpu` and the `extern "C"` block with the
//!   shared definitions of earlier slices (e.g. slices 01/54/56 define
//!   the same `Cpu`, `in_regions`, `g_trace_imports`); `in_regions`
//!   (`memory.c:125`), `strip_pac_impl` (`memory.c:181`, slice 54) and
//!   `g_trace_imports` (`memory.c:5`) stay C-owned until their slices
//!   are unified.
//! - `tl_host_call_fp` (`host_call.s:46-106`) stays assembly: a Rust
//!   port needs a SysV trampoline loading xmm0..7 and `rax = nfp` for a
//!   dynamically-typed callee, which typed Rust calls cannot express.
//!   Link the asm object as C does, or write it with `global_asm!` in
//!   the host-call slice — do not replace it with direct Rust calls to
//!   the libm functions here.
//! - Call-site order: this block sits in `host_call_dispatch` after the
//!   dlopen/dlsym handling and before the variadic FP printf path
//!   (`hostcall.c:2098`) and the generic GP path. `true` from
//!   `try_host_call_math_fp` maps to C's `return`.
//! - CPU storage: C uses the `_Thread_local cpu` global; this slice
//!   takes `&mut Cpu` instead. Integration must thread/sync the
//!   thread's `Cpu` at the call site (same TODO as slices 01/54).
//! - Trace line: C uses `fprintf(stderr, "tl-run: FP host call %s
//!   nfp=%d\n", ...)`; here it is `writeln!(io::stderr(), ...)` with a
//!   lossy name render.
//!   Trace-only divergence for non-UTF-8 names; restore byte-exact
//!   `fprintf` at integration if that ever matters.
//! - Hardening (separate slice, not this one): replace the raw guest
//!   `sp` stack pointer with `guest_stack_slot`-style safe copies, and
//!   consider filling the missing `f`-suffixed table entries. Both
//!   change observable C behaviour, so neither is done here.
//! - Not ported (absent in C): `long double` variants (`fabsl`, `fmal`,
//!   `powl`, ...), FP results written anywhere but `v[0]`,
//!   and the printf/other `tl_host_call_fp` call sites (`hostcall.c:216`,
//!   `:1361`), which are their own slices.

use std::ffi::{c_long, c_void, CStr};
use std::io::{self, Write as _};
use std::ptr;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// `tl.h:38` (defined `memory.c:5`): gates the trace line below.
    /// C `_Bool`; Rust `bool` has the same 1-byte repr here, as in
    /// slices 01/56.
    pub static mut g_trace_imports: bool;
    /// `memory.c:125` — "is `[addr, addr+size)` inside one guest region?"
    pub fn in_regions(addr: u64, size: u64) -> bool;
    /// `memory.c:181` — conditional PAC strip (slice 54); the C call
    /// site uses the `tl.h:58` inline, which forwards here.
    pub fn strip_pac_impl(addr: u64) -> u64;
    /// `tl.h:30-32`, implemented in `host_call.s:46-106` (asm, see TODOs).
    /// `long` is `c_long` (i64 on this LP64 target); `unsigned __int128`
    /// is `u128`. The callee is dynamically typed: the asm loads
    /// xmm0..7 from `fp_bits[0..8]` and puts `nfp` in `rax`.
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
}

#[cfg(unix)]
const _: () = assert!(std::mem::size_of::<c_long>() == 8);
const _: () = assert!(std::mem::size_of::<u128>() == 16);

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61` (`v_flag` is C's `V`; `v` is `v[32][2]`).
/// `x[30]` is the link register the dispatch block returns through.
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

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Cpu>() == 784);

// ---------------------------------------------------------------------------
// math_fp_nargs (hostcall.c:146-154)
// ---------------------------------------------------------------------------

/// Number of GP argument registers forwarded to `tl_host_call_fp`.
pub const GP_ARG_COUNT: usize = 6;
/// Entries in the FP-bits array; the asm loads all 8 xmm registers.
pub const FP_ARG_CAPACITY: usize = 8;
/// Guest link-register index read for the return `pc`.
pub const LR_INDEX: usize = 30;
/// Guest-stack probe size in C's `in_regions(cpu.sp, 64)`.
pub const MATH_FP_STACK_PROBE_BYTES: u64 = 64;
/// Stack slots forwarded when the probe passes: C's hardcoded `ns = 8`.
pub const MATH_FP_STACK_SLOTS: c_long = 8;

/// One-argument FP functions (`hostcall.c:147`), in C order, including
/// the `f`-suffixed float versions present there (46 entries).
pub const ONE_ARG_FP_FUNCS: &[&str] = &[
    "fabs", "sqrt", "cbrt", "exp", "exp2", "log", "log2", "log10", "sin", "cos",
    "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh", "floor", "ceil",
    "round", "trunc", "rint", "nearbyint", "erf", "tgamma", "expm1", "log1p",
    "fabsf", "sqrtf", "expf", "logf", "sinf", "cosf", "tanf", "asinf", "acosf",
    "atanf", "sinhf", "coshf", "tanhf", "floorf", "ceilf", "roundf", "truncf",
    "rintf", "erff",
];

/// Two-argument FP functions (`hostcall.c:148`), in C order (17 entries).
pub const TWO_ARG_FP_FUNCS: &[&str] = &[
    "pow", "fmod", "hypot", "atan2", "copysign", "remainder", "fmax", "fmin",
    "fdim", "nextafter", "powf", "fmodf", "hypotf", "atan2f", "copysignf",
    "fmaxf", "fminf",
];

/// `ldexp`/`scalbn` (`hostcall.c:152`): one FP argument plus one GP int
/// argument (the exponent, arriving in `x[1]`), so they report 1.
pub const ONE_FP_PLUS_GP_INT_FUNCS: &[&str] = &["ldexp", "scalbn"];

fn name_in(table: &[&str], name: &[u8]) -> bool {
    table.iter().any(|candidate| candidate.as_bytes() == name)
}

/// Port of `math_fp_nargs` (`hostcall.c:146-154`). Returns the FP
/// argument count for `tl_host_call_fp`'s `nfp`/`rax`: 3 for
/// `fma`/`fmaf`, 1 or 2 for the table entries, 1 for `ldexp`/`scalbn`,
/// and 0 for anything else (caller falls through to later dispatch).
/// Comparison is by C string bytes up to the first NUL, exactly like
/// `strcmp`; no underscore stripping is done here.
pub fn math_fp_nargs(name: &CStr) -> i32 {
    let name = name.to_bytes();
    if name == b"fma" || name == b"fmaf" {
        3
    } else if name_in(ONE_ARG_FP_FUNCS, name) {
        1
    } else if name_in(TWO_ARG_FP_FUNCS, name) {
        2
    } else if name_in(ONE_FP_PLUS_GP_INT_FUNCS, name) {
        1 // C comment: "+ 1 GP int arg" (hostcall.c:152)
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Argument packing for the dispatch block (hostcall.c:2089-2091)
// ---------------------------------------------------------------------------

/// `for (i = 0; i < mnfp; i++) fp[i] = cpu.v[i][0];` over a zero-initialised
/// `unsigned __int128 fp[8]`: only the low 64 bits of each vector register
/// are copied (zero-extended), `v[i][1]` is discarded. C's `mnfp` comes
/// from the table above (1..=3); out-of-range counts are clamped here
/// purely as a safety net outside that precondition.
pub fn pack_fp_args(v: &[[u64; 2]; 32], nfp: i32) -> [u128; FP_ARG_CAPACITY] {
    let mut fp = [0u128; FP_ARG_CAPACITY];
    let n = (nfp.clamp(0, FP_ARG_CAPACITY as i32)) as usize;
    for (slot, reg) in fp[..n].iter_mut().zip(v.iter()) {
        *slot = u128::from(reg[0]);
    }
    fp
}

/// The stack-args selection of `hostcall.c:2090-2091`:
/// `in_regions(sp, 64) ? ((uint64_t *)sp, 8) : (NULL, 0)`. The pointer
/// is the raw guest address cast to a host pointer, as in C; the asm
/// callee copies `n_stack` qwords from it. The predicate is consulted
/// exactly once, with size 64.
pub fn math_fp_stack_args(
    sp: u64,
    in_regions: impl FnOnce(u64, u64) -> bool,
) -> (*mut u64, c_long) {
    if in_regions(sp, MATH_FP_STACK_PROBE_BYTES) {
        (sp as *mut u64, MATH_FP_STACK_SLOTS)
    } else {
        (ptr::null_mut(), 0)
    }
}

/// A fully packed call, mirroring the locals of the C block.
#[derive(Debug)]
pub struct MathFpCall {
    /// `cpu.x[0..6]` as `long` bit patterns, unchanged.
    pub gp: [c_long; GP_ARG_COUNT],
    /// Packed FP bits, always 8 entries (see `pack_fp_args`).
    pub fp: [u128; FP_ARG_CAPACITY],
    /// FP argument count (`mnfp`), also what the asm puts in `rax`.
    pub nfp: i32,
    /// Raw guest-stack pointer, or null when the probe failed.
    pub stack_args: *mut u64,
    /// `MATH_FP_STACK_SLOTS` when `stack_args` is non-null, else 0.
    pub n_stack: c_long,
}

/// The `mnfp != 0` guard plus packing (`hostcall.c:2087-2091`): returns
/// `None` for non-table names without consulting `in_regions` at all,
/// exactly as C only probes `cpu.sp` inside the `if (mnfp)` block.
pub fn prepare_math_fp_call(
    cpu: &Cpu,
    name: &CStr,
    in_regions: impl FnOnce(u64, u64) -> bool,
) -> Option<MathFpCall> {
    let nfp = math_fp_nargs(name);
    if nfp == 0 {
        return None;
    }
    let gp: [c_long; GP_ARG_COUNT] = [
        cpu.x[0] as c_long,
        cpu.x[1] as c_long,
        cpu.x[2] as c_long,
        cpu.x[3] as c_long,
        cpu.x[4] as c_long,
        cpu.x[5] as c_long,
    ];
    let (stack_args, n_stack) = math_fp_stack_args(cpu.sp, in_regions);
    Some(MathFpCall {
        gp,
        fp: pack_fp_args(&cpu.v, nfp),
        nfp,
        stack_args,
        n_stack,
    })
}

/// Result write-back, in C's order (`hostcall.c:2095-2096`): GP return
/// to `x[0]`, then the 16-byte FP result into both lanes of `v[0]`
/// (C's `memcpy(cpu.v[0], &out, 16)`, reproduced byte-for-byte), then
/// `pc = strip_pac(cpu.x[30])`.
pub fn apply_math_fp_result(
    cpu: &mut Cpu,
    gp_return: c_long,
    fp_out: u128,
    strip_pac: impl FnOnce(u64) -> u64,
) {
    cpu.x[0] = gp_return as u64;
    let bytes = fp_out.to_ne_bytes();
    // SAFETY: `bytes` is 16 bytes and `cpu.v[0]` is 16 bytes
    // (`[[u64; 2]; _]`), so the copy stays within both objects; this is
    // the C `memcpy(cpu.v[0], &out, 16)` with `out` a native `u128`.
    unsafe {
        ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            cpu.v[0].as_mut_ptr() as *mut u8,
            std::mem::size_of::<u128>(),
        );
    }
    cpu.pc = strip_pac(cpu.x[LR_INDEX]);
}

// ---------------------------------------------------------------------------
// The dispatch block (hostcall.c:2087-2097)
// ---------------------------------------------------------------------------

/// The `if (mnfp) { ... }` block with its extern dependencies injected:
/// `in_regions`, the PAC strip, and the host call itself are parameters
/// so the packing/write-back can be tested without the C registry or
/// the asm trampoline. Returns `false` (C falls through) when
/// `math_fp_nargs(name) == 0`, without probing the stack or calling
/// the host. When `trace_imports` holds, emits C's trace line before
/// the call. `host_call_fp` receives the packed arguments in the same
/// shape `tl_host_call_fp` takes them, plus a mutable `fp_out` slot
/// that this path always provides (never NULL, unlike `hostcall.c:216`).
pub fn host_call_math_fp_with(
    cpu: &mut Cpu,
    name: &CStr,
    func: *mut c_void,
    trace_imports: bool,
    in_regions: impl FnOnce(u64, u64) -> bool,
    strip_pac: impl FnOnce(u64) -> u64,
    host_call_fp: impl FnOnce(
        *mut c_void,
        [c_long; GP_ARG_COUNT],
        *mut u128,
        c_long,
        *mut u64,
        c_long,
        *mut u128,
    ) -> c_long,
) -> bool {
    let Some(mut call) = prepare_math_fp_call(cpu, name, in_regions) else {
        return false;
    };
    if trace_imports {
        // C: fprintf(stderr, "tl-run: FP host call %s nfp=%d\n", name, mnfp)
        let _ = writeln!(
            io::stderr(),
            "tl-run: FP host call {} nfp={}",
            name.to_string_lossy(),
            call.nfp
        );
    }
    let mut out: u128 = 0;
    let r = host_call_fp(
        func,
        call.gp,
        call.fp.as_mut_ptr(),
        c_long::from(call.nfp),
        call.stack_args,
        call.n_stack,
        &mut out,
    );
    apply_math_fp_result(cpu, r, out, strip_pac);
    true
}

/// `host_call_math_fp_with` wired to the real C/asm externs. At the C
/// call site this replaces the whole `if (mnfp) { ...; return; }`
/// block; `true` maps to C's `return` from `host_call_dispatch`.
pub fn try_host_call_math_fp(cpu: &mut Cpu, name: &CStr, func: *mut c_void) -> bool {
    // SAFETY: `g_trace_imports` is a plain C `_Bool` global
    // (`memory.c:5`); read it fresh each call, as C does.
    let trace_imports = unsafe { ptr::addr_of!(g_trace_imports).read() };
    host_call_math_fp_with(
        cpu,
        name,
        func,
        trace_imports,
        |addr, size| {
            // SAFETY: plain integers, as in C's `in_regions(cpu.sp, 64)`.
            unsafe { in_regions(addr, size) }
        },
        |addr| {
            // SAFETY: `strip_pac_impl` is the C function behind the
            // `strip_pac(cpu.x[30])` call at the C call site.
            unsafe { strip_pac_impl(addr) }
        },
        |func, gp, fp, nfp, stack, ns, out| {
            // SAFETY: `fp` points at the caller's live `[u128; 8]`,
            // `out` at a live `u128` slot, and `stack` is either null
            // with `ns == 0` or a guest-stack pointer the asm copies
            // `ns` qwords from — the exact contract of the C call.
            unsafe {
                tl_host_call_fp(
                    func, gp[0], gp[1], gp[2], gp[3], gp[4], gp[5], fp, nfp, stack, ns, out,
                )
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::ffi::CString;

    fn nargs(name: &str) -> i32 {
        math_fp_nargs(&CString::new(name).unwrap())
    }

    #[test]
    fn fma_family_is_three_and_wins_first() {
        assert_eq!(nargs("fma"), 3);
        assert_eq!(nargs("fmaf"), 3);
    }

    #[test]
    fn one_arg_table_matches_c_exactly_in_size_and_spots() {
        assert_eq!(ONE_ARG_FP_FUNCS.len(), 46);
        for name in [
            "fabs", "sqrt", "cbrt", "exp", "exp2", "log", "log2", "log10",
            "sin", "cos", "tan", "asin", "acos", "atan", "sinh", "cosh",
            "tanh", "floor", "ceil", "round", "trunc", "rint", "nearbyint",
            "erf", "tgamma", "expm1", "log1p", "fabsf", "sqrtf", "expf",
            "logf", "sinf", "cosf", "tanf", "asinf", "acosf", "atanf",
            "sinhf", "coshf", "tanhf", "floorf", "ceilf", "roundf", "truncf",
            "rintf", "erff",
        ] {
            assert_eq!(nargs(name), 1, "{name}");
        }
        for entry in ONE_ARG_FP_FUNCS {
            assert_eq!(nargs(entry), 1, "{entry}");
        }
    }

    #[test]
    fn two_arg_table_matches_c_exactly_in_size_and_spots() {
        assert_eq!(TWO_ARG_FP_FUNCS.len(), 17);
        for name in [
            "pow", "fmod", "hypot", "atan2", "copysign", "remainder", "fmax",
            "fmin", "fdim", "nextafter", "powf", "fmodf", "hypotf", "atan2f",
            "copysignf", "fmaxf", "fminf",
        ] {
            assert_eq!(nargs(name), 2, "{name}");
        }
        for entry in TWO_ARG_FP_FUNCS {
            assert_eq!(nargs(entry), 2, "{entry}");
        }
    }

    #[test]
    fn ldexp_and_scalbn_report_one_fp_arg_not_two() {
        assert_eq!(nargs("ldexp"), 1);
        assert_eq!(nargs("scalbn"), 1);
        assert!(!ONE_ARG_FP_FUNCS.contains(&"ldexp"));
        assert!(!ONE_ARG_FP_FUNCS.contains(&"scalbn"));
    }

    #[test]
    fn gaps_in_the_c_tables_are_preserved() {
        // f-suffixed float versions missing from the C tables.
        for name in [
            "cbrtf", "exp2f", "log2f", "log10f", "expm1f", "log1pf",
            "tgammaf", "nearbyintf", "remainderf", "fdimf", "nextafterf",
            "ldexpf", "scalbnf", "scalbln",
        ] {
            assert_eq!(nargs(name), 0, "{name}");
        }
        // Long-double forms and unrelated libm entries are absent too.
        for name in ["fabsl", "expl", "fmal", "powl", "nan", "inf", "ilogb"] {
            assert_eq!(nargs(name), 0, "{name}");
        }
        // No underscore stripping, case folding, or trimming inside.
        for name in ["_fabs", "FABS", "fabs ", " fabs", ""] {
            assert_eq!(nargs(name), 0, "{name:?}");
        }
    }

    fn sample_v() -> [[u64; 2]; 32] {
        let mut v = [[0u64; 2]; 32];
        v[0] = [0x1111_2222_3333_4444, 0xAAAA_BBBB_CCCC_DDDD];
        v[1] = [0x5555_6666_7777_8888, 0x9999_0000_1111_2222];
        v[2] = [0xDEAD_BEEF_CAFE_F00D, 0x0123_4567_89AB_CDEF];
        v
    }

    #[test]
    fn pack_copies_only_low_lanes_and_zeroes_the_rest() {
        let v = sample_v();
        let fp = pack_fp_args(&v, 2);
        assert_eq!(fp[0], u128::from(v[0][0])); // high lane dropped
        assert_eq!(fp[1], u128::from(v[1][0]));
        assert!(fp[2..].iter().all(|&x| x == 0));

        assert_eq!(pack_fp_args(&v, 0), [0u128; 8]);
        let fp3 = pack_fp_args(&v, 3);
        assert_eq!(fp3[2], u128::from(v[2][0]));
        // Safety clamp outside the C precondition (mnfp is 1..=3 there).
        assert_eq!(pack_fp_args(&v, -1), [0u128; 8]);
        assert_eq!(pack_fp_args(&v, 99)[2], u128::from(v[2][0]));
    }

    #[test]
    fn stack_args_probe_sp_for_64_bytes_then_pass_all_8_slots() {
        let probed = Cell::new(None::<(u64, u64)>);
        let (stack, ns) =
            math_fp_stack_args(0x1000_0000, |addr, size| {
                probed.set(Some((addr, size)));
                true
            });
        assert_eq!(probed.get(), Some((0x1000_0000, 64)));
        assert_eq!(stack as usize as u64, 0x1000_0000);
        assert_eq!(ns, MATH_FP_STACK_SLOTS);

        let (stack, ns) = math_fp_stack_args(0x1000_0000, |_, _| false);
        assert!(stack.is_null());
        assert_eq!(ns, 0);
    }

    #[test]
    fn prepare_skips_probe_and_call_for_non_table_names() {
        let mut cpu = Cpu::new();
        cpu.sp = 0x2000;
        let probed = Cell::new(false);
        assert!(prepare_math_fp_call(
            &cpu,
            &CString::new("printf").unwrap(),
            |_, _| {
                probed.set(true);
                true
            },
        )
        .is_none());
        assert!(!probed.get(), "C probes the stack only inside if (mnfp)");
    }

    #[test]
    fn prepare_for_ldexp_keeps_gp_exponent_and_one_fp_arg() {
        let mut cpu = Cpu::new();
        cpu.x[..GP_ARG_COUNT].copy_from_slice(&[10, 20, 30, 40, 50, 60]);
        cpu.v = sample_v();
        cpu.sp = 0x3000;
        let call = prepare_math_fp_call(
            &cpu,
            &CString::new("ldexp").unwrap(),
            |addr, size| addr == 0x3000 && size == 64,
        )
        .unwrap();
        assert_eq!(call.gp, [10, 20, 30, 40, 50, 60]);
        assert_eq!(call.nfp, 1);
        assert_eq!(call.fp[0], u128::from(cpu.v[0][0]));
        assert!(call.fp[1..].iter().all(|&x| x == 0));
        assert_eq!(call.stack_args as usize as u64, 0x3000);
        assert_eq!(call.n_stack, 8);
    }

    #[test]
    fn result_writeback_order_and_fp_out_memcpy() {
        let mut cpu = Cpu::new();
        cpu.x[0] = 0x0BAD;
        cpu.x[LR_INDEX] = 0xABCD_0000_0000_1000;
        cpu.v[0] = [0xDEAD, 0xBEEF];
        let out: u128 = 0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF00;
        let stripped_from = Cell::new(0u64);
        apply_math_fp_result(&mut cpu, -7, out, |addr| {
            stripped_from.set(addr);
            addr & 0x0000_FFFF_FFFF_FFFF
        });
        assert_eq!(cpu.x[0], (-7i64) as u64);
        // memcpy of the native u128: low lane first on this LE target.
        assert_eq!(cpu.v[0][0], out as u64);
        assert_eq!(cpu.v[0][1], (out >> 64) as u64);
        assert_eq!(stripped_from.get(), 0xABCD_0000_0000_1000);
        assert_eq!(cpu.pc, 0x1000);
    }

    #[test]
    fn dispatch_block_packs_calls_and_writes_back() {
        let mut cpu = Cpu::new();
        cpu.x[..GP_ARG_COUNT].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        cpu.x[LR_INDEX] = 0xFFFF_0000_0000_2000;
        cpu.v = sample_v();
        let expected_fp0 = u128::from(cpu.v[0][0]);
        let expected_fp1 = u128::from(cpu.v[1][0]);
        cpu.sp = 0x4000;
        let recorded: RefCell<Vec<(usize, [i64; 6], [u128; 8], i64, usize, i64)>> =
            RefCell::new(Vec::new());
        let func = 0x1234usize as *mut c_void;
        let handled = host_call_math_fp_with(
            &mut cpu,
            &CString::new("pow").unwrap(),
            func,
            false,
            |addr, size| addr == 0x4000 && size == 64,
            |addr| addr & 0x0000_FFFF_FFFF_FFFF,
            |f, gp, fp, nfp, stack, ns, out| {
                // SAFETY: the caller passes a live [u128; 8] and out slot.
                let fp_copy = unsafe { std::slice::from_raw_parts(fp, FP_ARG_CAPACITY) }.to_vec();
                let mut arr = [0u128; 8];
                arr.copy_from_slice(&fp_copy);
                recorded.borrow_mut().push((
                    f as usize,
                    gp,
                    arr,
                    nfp,
                    stack as usize,
                    ns,
                ));
                // SAFETY: `out` is the caller's live fp_out slot.
                unsafe { *out = 0xAAAA_0000_0000_0001_0000_0000_0000_0002 };
                42
            },
        );
        assert!(handled);
        let rec = recorded.borrow();
        assert_eq!(rec.len(), 1);
        let (f, gp, fp, nfp, stack, ns) = rec[0];
        assert_eq!(f, 0x1234);
        assert_eq!(gp, [1, 2, 3, 4, 5, 6]);
        assert_eq!(fp[0], expected_fp0);
        assert_eq!(fp[1], expected_fp1);
        assert_eq!(nfp, 2);
        assert_eq!(stack, 0x4000);
        assert_eq!(ns, 8);
        drop(rec);
        assert_eq!(cpu.x[0], 42);
        assert_eq!(cpu.v[0][0], 0x0000_0000_0000_0002);
        assert_eq!(cpu.v[0][1], 0xAAAA_0000_0000_0001);
        assert_eq!(cpu.pc, 0x2000);
    }

    #[test]
    fn dispatch_block_falls_through_without_calling_for_non_table_names() {
        let mut cpu = Cpu::new();
        cpu.pc = 0x999;
        let called = Cell::new(false);
        let handled = host_call_math_fp_with(
            &mut cpu,
            &CString::new("exp2f").unwrap(), // C table gap: returns 0
            ptr::null_mut(),
            false,
            |_, _| panic!("stack probe must not run when mnfp == 0"),
            |addr| addr,
            |_, _, _, _, _, _, _| {
                called.set(true);
                0
            },
        );
        assert!(!handled);
        assert!(!called.get());
        assert_eq!(cpu.pc, 0x999);
    }
}
