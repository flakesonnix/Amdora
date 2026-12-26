//! Slice 62 — printf-family float conversion (`try_printf_fp`): dispatch a
//! guest variadic `printf`/`fprintf`/`sprintf`/`snprintf`/`dprintf` call to
//! the host function with float arguments in FP registers, by reading the
//! format string from guest memory and re-marshalling the Darwin variadic
//! stack slots into host GP / FP / stack arguments.
//!
//! C sources ported:
//! - `src/hostcall.c:7-17` — `variadic_fixed`: the name -> number of fixed
//!   (non-variadic) arguments table (`printf` 1, `snprintf` 3, `openat` 3,
//!   `printf_chk` 5, ...). On a hit it returns the canonical table string
//!   and stores the count through `*fixed`; on a miss it returns `NULL`
//!   and leaves `*fixed` untouched.
//! - `src/hostcall.c:155-162` — `guest_stack_slot(sp, idx)`: read the
//!   8-byte guest stack slot at `sp + idx*8`, returning 0 when the slot is
//!   outside the registered guest regions or when the guarded copy faults.
//! - `src/hostcall.c:163-219` — `try_printf_fp(name, fn, fixed)`, including
//!   the immediately preceding context that gives it meaning: :2098 calls
//!   it as `if (variadic_fixed(name, &fx) && try_printf_fp(name, fn, fx))`
//!   after the `math_fp_nargs` block and before every other host-call path.
//! - Declarations referenced from `src/tl.h`: `tl_host_call_fp` (:30-32),
//!   `g_trace_imports` (:38), `in_regions`/`rd_mem`/`strip_pac` (:53-58)
//!   and the `Cpu` layout (:61, here only `x`, `sp`, `pc` are used).
//!   `in_regions` (`src/memory.c:125-145`), `rd_mem` (:153-163) and
//!   `strip_pac_impl` (:181) stay C-owned and are declared `extern "C"`.
//! - `src/host_call.s:46-106` — `tl_host_call_fp` itself (referenced only):
//!   it loads xmm0-7 unconditionally from the FP-bits array, puts `nfp` in
//!   `rax` (`al`), and stores xmm0 to `fp_out` only when non-NULL. This
//!   slice always passes `NULL` for `fp_out`, exactly as C does.
//!
//! Darwin variadic layout (the reason this function exists): on Darwin
//! arm64 every variadic argument lives in an 8-byte stack slot at
//! `[sp], [sp+8], ...` in declaration order, whatever its class — there
//! is no GP/FP register split for varargs (cf. the comment at
//! `hostcall.c:2178`). So the guest caller supplies fixed arguments in
//! `x0..` and *all* variadic arguments (GP and FP alike) packed on its
//! stack. The host (x86-64 SysV) wants GP arguments in registers, FP
//! arguments in xmm registers and only the overflow on the stack, hence
//! the re-marshalling below: one shared `slot` counter walks the guest
//! stack once, in format order, while GP values fill the remaining host
//! GP slots and FP values fill `fp[0..8]`, with anything past those
//! capacities spilling into the shared host stack buffer.
//!
//! Format-scan quirks preserved from the C (do not "fix" while
//! integrating; each is exercised by a test):
//! - Two passes over the format, kept as two loops as in C. Pass 1 only
//!   classifies: it requires at least one float conversion and rejects
//!   the whole call on a positional `$` or on `%Lf`. Pass 2 re-parses and
//!   marshals; it has no `$`/`L` handling of its own (unreachable after
//!   pass 1), so in isolation a `$` there is just an unknown conversion.
//! - `%%` is skipped as a pair before any parsing (`i++` in the body plus
//!   the loop increment), so `"%%f"` has no float conversion.
//! - Flags are exactly `-+ #0'` (space, `#`, `0`, apostrophe included); a
//!   leading `0` is eaten by the *flags* loop, not the width loop.
//! - Width is `*` *or* digits, never both: after `*` no digits are
//!   consumed, so in `"%*5f"` the `5` becomes the (unknown) conversion
//!   character and the `f` is literal text — no float conversion at all.
//! - Positional `$` is only recognised immediately after the width
//!   (digits or `*`) or immediately after the precision (digits or `*`).
//!   `bad` does not abort mid-conversion: the rest of that conversion is
//!   parsed first, then the function returns `false` — even if an earlier
//!   conversion already set `hasf`.
//! - Length modifiers are a greedy run of `hljzt`; a single optional `L`
//!   may follow. `L` only rejects when the conversion is a float
//!   (`fFeEgGaA`): `"%Ld"` is fine (just not a float), `"%Lf"` rejects,
//!   `"%Lhf"` parses `L` then sees `h` as an unknown conversion.
//! - A format ending mid-conversion (`"%"`, `"%5"`, `"%."`) simply ends
//!   the scan; `hasf` decides. An unknown conversion character consumes
//!   *no* stack slot in pass 2 and does not stop the scan.
//! - Pass 2 conversion classes are exactly floats `fFeEgGaA` and GP
//!   `diouxXcspn`. `*` for width and for precision each consume one GP
//!   slot, in that order, before the conversion's own argument.
//! - Capacities are hard: 6 GP (including the fixed prefix), 8 FP, 16
//!   shared stack slots. `GP_OR_STACK` and the FP branch evaluate
//!   `guest_stack_slot(cpu.sp, slot++)` *before* the capacity checks, so
//!   dropped arguments still advance `slot` and later arguments still
//!   come from the right guest stack offsets. FP overflow (9th float
//!   onwards) goes to the same shared stack buffer as GP overflow, in
//!   format order.
//! - FP slots are forwarded as raw bits: the 64-bit guest slot is
//!   zero-extended into the 128-bit `fp[]` entry. (A varargs `float` has
//!   already been promoted to `double` by the guest caller, so the slot
//!   holds double bits in its low half.)
//! - The family gate is narrower than the `variadic_fixed` table:
//!   `wprintf`/`fwprintf`/`swprintf` and `printf_chk`/`__printf_chk`
//!   never take this path (`fixed > 3` would reject the `_chk` ones
//!   anyway). A `false` return leaves `cpu` completely untouched and the
//!   caller falls through to the generic variadic path.
//! - The format is read byte-by-byte with `rd_mem(ptr+i, 1)` for
//!   `i in 0..2000`, stopping after the first NUL; a format with no NUL
//!   in 2000 bytes is truncated at `fmt[2000] = 0` inside the 2048-byte
//!   buffer.
//! - `guest_stack_slot` computes `sp + (uint64_t)idx * 8` with wrapping
//!   unsigned arithmetic, returns 0 without touching memory when
//!   `!in_regions(a, 8)`, and on the `sigsetjmp` fault path returns 0
//!   *without clearing* `g_fault_armed` (C leaves it set; preserved here
//!   and flagged in the TODOs).
//! - The dead `uint64_t *gs = (uint64_t *)(uintptr_t)cpu.sp;` at
//!   `hostcall.c:193` is declared and never used in C; it is omitted.
//! - `isdigit` is ported as ASCII `0..=9`: the C binary never calls
//!   `setlocale`, so the C locale applies and the two agree.
//!
//! Integration TODOs:
//! - Call site: wire `try_printf_fp_current` (or `try_printf_fp` with the
//!   unified `Cpu`) at `hostcall.c:2098`, i.e. after the `math_fp_nargs`
//!   block and before the filesystem/string/sret/generic paths, behind
//!   the same short-circuit: `variadic_fixed` miss => `try_printf_fp` is
//!   never called. The generic variadic fallback at `hostcall.c:2177`
//!   (which also uses `guest_stack_slot`) is a separate slice.
//! - Merge the locally defined `Cpu`/`CPU`, the `SigJmpBuf`/`FAULT_JB`/
//!   `FAULT_ARMED` thread-locals and the `extern "C"` block with slices
//!   01/20/54. In particular the C fault handler (`memory.c:15-21`)
//!   checks C's `_Thread_local g_fault_armed`/`g_fault_jb`
//!   (`memory.c:11`); until the storage is unified (extern TLS or a
//!   Rust-installed handler), a fault during the guarded copy in
//!   `guest_stack_slot_read64_guarded` would take C's `_exit(128+sig)`
//!   instead of longjmp-ing back here. `guest_stack_slot` is `static`
//!   in C, so at integration either this Rust copy or a de-staticed C
//!   original must be the single implementation.
//! - `tl_host_call_fp`'s `long` parameters are declared `i64` (LP64
//!   Darwin, as in `tl.h:30-32`); `unsigned __int128 *` is `*const u128`.
//!   The host stub reads all 8 FP entries via unaligned loads regardless
//!   of `nfp`, which is why `fp` must stay zero-initialised exactly as in
//!   C (`= {0}`), and `fp_out = NULL` discards any FP result (printf
//!   returns its count in GP `rax`, which lands in `cpu.x[0]`).
//! - The trace line uses `eprintln!` instead of `fprintf(stderr, ...)`
//!   (as in slice 49), with the C-style name rendered lossily; import
//!   names are ASCII identifiers in practice. `g_trace_imports` is read
//!   once at entry rather than at the trace point; nothing between can
//!   change it observably.
//! - Defensive divergences only where C would crash: a null `name` in
//!   `variadic_fixed_c` returns null instead of crashing in `strcmp`, a
//!   null `fixed` out-pointer is not written, and `marshal_printf_fp`
//!   tolerates `fixed <= 0` / short `cpu_x` instead of indexing with a
//!   negative `ngp`. All are unreachable behind the `1..=3` gate that
//!   `try_printf_fp_with` enforces first, as in C.

use std::cell::{Cell, RefCell, UnsafeCell};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr;

/// Host GP argument count: `gp[6]` in C, filled from the fixed prefix
/// plus GP-class variadic arguments.
pub const GP_ARG_COUNT: usize = 6;
/// Host FP register count: `fp[8]` (`unsigned __int128 fp[8]` in C);
/// xmm0-7 in the host stub.
pub const FP_ARG_COUNT: usize = 8;
/// Shared host stack capacity: `sbuf[16]` in C, for GP overflow and for
/// the 9th and later FP arguments, in format order.
pub const STACK_ARG_CAPACITY: usize = 16;
/// Guest stack slot size: every Darwin variadic slot is 8 bytes.
pub const GUEST_SLOT_SIZE: u64 = 8;
/// C format buffer: `char fmt[2048]`.
pub const FMT_BUF_SIZE: usize = 2048;
/// C read bound: `for (int i = 0; i < 2000; i++)` in the format copy.
pub const FMT_READ_LIMIT: u64 = 2000;
/// `fixed` gate lower bound in `try_printf_fp`: `fixed < 1` rejects.
pub const PRINTF_FP_MIN_FIXED: c_int = 1;
/// `fixed` gate upper bound in `try_printf_fp`: `fixed > 3` rejects.
pub const PRINTF_FP_MAX_FIXED: c_int = 3;

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`. This slice uses only `x[0..6]`, `x[30]`,
/// `sp` and `pc`; the remaining fields keep the C layout for merging.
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
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// Opaque `sigjmp_buf` storage. Over-allocated for Darwin arm64
/// (same approach as slice 20); only `sigsetjmp`/`siglongjmp` touch it.
#[repr(C, align(8))]
pub struct SigJmpBuf {
    words: [u64; 32],
}

impl SigJmpBuf {
    const fn zeroed() -> Self {
        SigJmpBuf { words: [0; 32] }
    }
}

thread_local! {
    /// Mirrors `_Thread_local sigjmp_buf g_fault_jb` (`memory.c:11`).
    static FAULT_JB: UnsafeCell<SigJmpBuf> = UnsafeCell::new(SigJmpBuf::zeroed());
    /// Mirrors `_Thread_local volatile sig_atomic_t g_fault_armed`
    /// (`memory.c:11`). See the TODOs: the C fault handler reads the C
    /// original, not this mirror, until integration unifies them.
    static FAULT_ARMED: crate::glue::VolCell<bool> = crate::glue::VolCell::new(false);
}

extern "C" {
    /// `tl.h:38`, defined in `memory.c:5` (plain C `bool`).
    pub static mut g_trace_imports: bool;
    /// `memory.c:125` — is `[addr, addr+size)` inside one guest region?
    fn in_regions(addr: u64, size: u64) -> bool;
    /// `memory.c:153` — validated guest-memory read of 1/2/4/8 bytes.
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `memory.c:181` — conditional PAC strip (see slice 54).
    fn strip_pac_impl(a: u64) -> u64;
    /// `tl.h:30-32` / `host_call.s:51` — call `func` SysV-style with up
    /// to 6 GP args, `nfp` FP bit-patterns in xmm registers and
    /// `n_stack` stack args; `fp_out` receives xmm0 when non-null.
    fn tl_host_call_fp(
        func: *mut c_void,
        a0: i64,
        a1: i64,
        a2: i64,
        a3: i64,
        a4: i64,
        a5: i64,
        fp_bits: *const u128,
        nfp: i64,
        stack_args: *const u64,
        n_stack: i64,
        fp_out: *mut u128,
    ) -> i64;
    fn sigsetjmp(env: *mut SigJmpBuf, savemask: c_int) -> c_int;
}

/// Port of the `tl.h:58` inline `strip_pac`, forwarding to
/// `strip_pac_impl` (`memory.c:181`).
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    // SAFETY: plain integer argument, as in C.
    unsafe { strip_pac_impl(a) }
}

// ---------------------------------------------------------------------------
// variadic_fixed (hostcall.c:7-17)
// ---------------------------------------------------------------------------

/// The C table, in C order, entries NUL-terminated as in the C string
/// literals so `variadic_fixed_c` can return the canonical pointer.
static VARIADIC_FIXED: &[(&[u8], c_int)] = &[
    (b"printf\0", 1),
    (b"fprintf\0", 2),
    (b"sprintf\0", 2),
    (b"snprintf\0", 3),
    (b"dprintf\0", 2),
    (b"scanf\0", 1),
    (b"fscanf\0", 2),
    (b"sscanf\0", 2),
    (b"syslog\0", 2),
    (b"open\0", 2),
    (b"openat\0", 3),
    (b"execl\0", 1),
    (b"execle\0", 1),
    (b"execlp\0", 1),
    (b"fcntl\0", 2),
    (b"ioctl\0", 3),
    (b"err\0", 2),
    (b"warn\0", 1),
    (b"errx\0", 2),
    (b"warnx\0", 1),
    (b"printf_chk\0", 5),
    (b"__printf_chk\0", 5),
    (b"wprintf\0", 1),
    (b"fwprintf\0", 2),
    (b"swprintf\0", 3),
];

/// Idiomatic port of `variadic_fixed`: `Some((canonical_name, fixed))`
/// on a hit — the canonical name is the table's own string, as in C —
/// and `None` on a miss. (C's miss also leaves `*fixed` untouched; see
/// `variadic_fixed_c` for that exact contract.)
pub fn variadic_fixed(name: &CStr) -> Option<(&'static CStr, c_int)> {
    for &(entry, fixed) in VARIADIC_FIXED {
        // Table entries are string literals above, always NUL-terminated.
        let canonical =
            CStr::from_bytes_with_nul(entry).expect("variadic_fixed entries are NUL-terminated");
        if canonical.to_bytes() == name.to_bytes() {
            return Some((canonical, fixed));
        }
    }
    None
}

/// C-shaped port of `variadic_fixed(const char *n, int *fixed)`
/// (`hostcall.c:7`): returns the canonical table pointer and writes
/// `*fixed` on a hit; returns null and leaves `*fixed` untouched on a
/// miss. Defensive divergences where C would crash: a null `name`
/// returns null (C: `strcmp(NULL, ...)`), and a null `fixed` is not
/// written (C: null dereference).
///
/// # Safety
/// `name` must be null or point to a valid NUL-terminated string;
/// `fixed` must be null or point to a writable `c_int`.
pub unsafe fn variadic_fixed_c(name: *const c_char, fixed: *mut c_int) -> *const c_char {
    if name.is_null() {
        return ptr::null();
    }
    // SAFETY: caller guarantees a valid NUL-terminated string.
    let name = unsafe { CStr::from_ptr(name) };
    match variadic_fixed(name) {
        Some((canonical, fixed_count)) => {
            if !fixed.is_null() {
                // SAFETY: caller guarantees a writable `c_int`.
                unsafe { *fixed = fixed_count };
            }
            canonical.as_ptr()
        }
        None => ptr::null(),
    }
}

/// The `try_printf_fp` family table (`hostcall.c:164`), deliberately
/// narrower than `VARIADIC_FIXED`: no `wprintf` family, no `_chk`.
static PRINTF_FP_FAMILY: &[&[u8]] = &[
    b"printf",
    b"fprintf",
    b"sprintf",
    b"snprintf",
    b"dprintf",
];

/// `true` iff `name` is one of the five printf-family names
/// `try_printf_fp` handles (`hostcall.c:164-166`).
pub fn is_printf_fp_family(name: &CStr) -> bool {
    PRINTF_FP_FAMILY
        .iter()
        .any(|family| *family == name.to_bytes())
}

// ---------------------------------------------------------------------------
// guest_stack_slot (hostcall.c:155-162)
// ---------------------------------------------------------------------------

/// Core of `guest_stack_slot` with the region predicate and the raw
/// 8-byte read as parameters, so the address arithmetic and the
/// zero-on-miss behaviour can be exercised without guest memory:
///
/// `a = sp + (uint64_t)idx * 8` (wrapping, so a negative `idx`
/// sign-extends exactly as in C); `!in_regions(a, 8)` yields 0 without
/// calling `read64`; otherwise the read's result is returned (the real
/// read returns 0 itself when its `sigsetjmp`-guarded copy faults).
pub fn guest_stack_slot_with<F, G>(sp: u64, idx: c_int, in_regions: F, read64: G) -> u64
where
    F: Fn(u64, u64) -> bool,
    G: Fn(u64) -> u64,
{
    let addr = sp.wrapping_add((idx as u64).wrapping_mul(GUEST_SLOT_SIZE));
    if !in_regions(addr, GUEST_SLOT_SIZE) {
        return 0;
    }
    read64(addr)
}

/// The guarded 8-byte copy from `guest_stack_slot`, mirroring C's
/// `sigsetjmp` / `g_fault_armed` dance (`hostcall.c:158-161`):
/// establish the jump buffer first, return 0 (leaving the armed flag
/// set, as C does) if it fires, otherwise arm, copy, disarm, return.
/// `addr` is not modified after `sigsetjmp`, and the jumped path never
/// reads the copy destination, so values are safe across the longjmp.
fn guest_stack_slot_read64_guarded(addr: u64) -> u64 {
    let mut value: u64 = 0;
    let jb = crate::s52::FAULT_JB.with(|buf| buf.get()).cast::<SigJmpBuf>();
    // SAFETY: jb is this thread's jump-buffer mirror; sigsetjmp either
    // returns 0 here or via siglongjmp from the fault handler.
    let jumped = unsafe { sigsetjmp(jb, 1) };
    if jumped != 0 {
        // C quirk preserved: g_fault_armed is NOT cleared on this path.
        return 0;
    }
    crate::s52::FAULT_ARMED.with(|armed| armed.set(true));
    // SAFETY: addr passed in_regions(addr, 8); value is a live u64.
    unsafe {
        ptr::copy_nonoverlapping(
            addr as *const u8,
            (&mut value as *mut u64).cast::<u8>(),
            GUEST_SLOT_SIZE as usize,
        );
    }
    crate::s52::FAULT_ARMED.with(|armed| armed.set(false));
    value
}

/// Port of `guest_stack_slot` (`hostcall.c:155-162`): the 8-byte guest
/// stack slot at `sp + idx*8`, or 0 when it is outside the registered
/// guest regions or the guarded copy faults.
pub fn guest_stack_slot(sp: u64, idx: c_int) -> u64 {
    guest_stack_slot_with(
        sp,
        idx,
        |addr: u64, size: u64| -> bool {
            // SAFETY: plain integer arguments, as in C.
            unsafe { in_regions(addr, size) }
        },
        guest_stack_slot_read64_guarded,
    )
}

// ---------------------------------------------------------------------------
// Format copy (hostcall.c:168-170)
// ---------------------------------------------------------------------------

/// Copy the guest format string at `fmtptr` into the fixed 2048-byte
/// buffer, byte-by-byte via `rd_mem(addr, 1)` for `i in 0..2000`,
/// stopping *after* the first NUL byte; with no NUL in 2000 bytes the
/// buffer is truncated by a NUL at index 2000. Bytes past the
/// terminator are zero here (uninitialised in C, but unreachable: both
/// scans stop at the NUL).
pub fn read_guest_format<R>(fmtptr: u64, read_mem: R) -> [u8; FMT_BUF_SIZE]
where
    R: Fn(u64, c_int) -> u64,
{
    let mut fmt = [0u8; FMT_BUF_SIZE];
    let mut fi = 0usize;
    for i in 0..FMT_READ_LIMIT {
        // (char)rd_mem(...) in C: keep the low byte verbatim.
        let c = read_mem(fmtptr.wrapping_add(i), 1) as u8;
        fmt[fi] = c;
        fi += 1;
        if c == 0 {
            break;
        }
    }
    fmt[fi] = 0;
    fmt
}

// ---------------------------------------------------------------------------
// Format scanning (hostcall.c:171-188 pass 1, 195-213 pass 2)
// ---------------------------------------------------------------------------

/// Byte at `i`, or the terminating NUL past the end. In C the format
/// buffer always holds a NUL at or before index 2000, so reads in
/// bounds; this helper gives the same answer for embedded slices.
fn fmt_byte(fmt: &[u8], i: usize) -> u8 {
    fmt.get(i).copied().unwrap_or(0)
}

/// Conversion flags: `strchr("-+ #0'", c)` in C.
const fn is_flag_byte(c: u8) -> bool {
    matches!(c, b'-' | b'+' | b' ' | b'#' | b'0' | b'\'')
}

/// Length modifiers: `strchr("hljzt", c)` in C. Note `L` is not here;
/// it is handled separately, once, after this run.
const fn is_length_byte(c: u8) -> bool {
    matches!(c, b'h' | b'l' | b'j' | b'z' | b't')
}

/// Float conversions: `strchr("fFeEgGaA", c)` in both C passes.
const fn is_float_conversion(c: u8) -> bool {
    matches!(c, b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A')
}

/// GP conversions for pass 2: `strchr("diouxXcspn", c)` in C.
const fn is_gp_conversion(c: u8) -> bool {
    matches!(
        c,
        b'd' | b'i' | b'o' | b'u' | b'x' | b'X' | b'c' | b's' | b'p' | b'n'
    )
}

/// `isdigit((unsigned char)c)` under the C locale (see the header).
const fn is_digit_byte(c: u8) -> bool {
    c.is_ascii_digit()
}

/// Outcome of the C pass-1 scan (`hostcall.c:172-189`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatScan {
    /// At least one float conversion, no positional `$`, no `%Lf`:
    /// `try_printf_fp` proceeds to pass 2 and the host call.
    HasFloat,
    /// Scan completed with no float conversion: `try_printf_fp`
    /// returns `false` and the caller falls through.
    NoFloat,
    /// A positional `$` (after width or precision) or a `%L` float
    /// conversion aborted the scan: `try_printf_fp` returns `false`
    /// immediately, discarding any float seen earlier.
    Rejected,
}

/// Pass 1 of `try_printf_fp` (`hostcall.c:172-189`), quirks included.
/// The loop shape mirrors the C `for` exactly: `%%` skips both bytes,
/// and after a conversion `i` lands on the conversion character with
/// the loop increment moving past it (here folded into `i = j + 1`).
pub fn classify_printf_format(fmt: &[u8]) -> FormatScan {
    let mut has_float = false;
    let mut i = 0usize;
    while fmt_byte(fmt, i) != 0 {
        if fmt_byte(fmt, i) != b'%' {
            i += 1;
            continue;
        }
        if fmt_byte(fmt, i + 1) == b'%' {
            i += 2;
            continue;
        }
        let mut j = i + 1;
        let mut bad = false;
        let mut is_l = false;
        while fmt_byte(fmt, j) != 0 && is_flag_byte(fmt_byte(fmt, j)) {
            j += 1;
        }
        if fmt_byte(fmt, j) == b'*' {
            j += 1;
        } else {
            while is_digit_byte(fmt_byte(fmt, j)) {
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
                while is_digit_byte(fmt_byte(fmt, j)) {
                    j += 1;
                }
            }
            if fmt_byte(fmt, j) == b'$' {
                bad = true;
            }
        }
        while fmt_byte(fmt, j) != 0 && is_length_byte(fmt_byte(fmt, j)) {
            j += 1;
        }
        if fmt_byte(fmt, j) == b'L' {
            is_l = true;
            j += 1;
        }
        let conv = fmt_byte(fmt, j);
        if bad {
            return FormatScan::Rejected;
        }
        if conv != 0 && is_float_conversion(conv) {
            if is_l {
                return FormatScan::Rejected;
            }
            has_float = true;
        }
        if conv == 0 {
            break;
        }
        i = j + 1;
    }
    if has_float {
        FormatScan::HasFloat
    } else {
        FormatScan::NoFloat
    }
}

/// The marshalled host arguments produced by pass 2
/// (`hostcall.c:190-213`). `ngp`/`next_slot` are C locals kept here
/// only so tests can observe the GP fill level and prove that dropped
/// arguments still advance the guest slot counter; the host call
/// itself uses `gp`, `fp`, `nfp`, `stack` and `ns`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarshaledPrintfFp {
    /// Six host GP arguments: fixed prefix from `cpu.x`, then GP-class
    /// variadic values in format order. Zero-padded past `ngp`.
    pub gp: [u64; GP_ARG_COUNT],
    /// Eight host FP bit-patterns: raw guest slots zero-extended into
    /// 128 bits, in format order. Zero-padded past `nfp`.
    pub fp: [u128; FP_ARG_COUNT],
    /// Shared host stack overflow (GP past 6, FP past 8), format order.
    pub stack: [u64; STACK_ARG_CAPACITY],
    /// Number of GP slots used (`ngp` in C).
    pub ngp: usize,
    /// Number of FP entries used (`nfp` in C), handed to the host stub
    /// as `al`.
    pub nfp: usize,
    /// Number of host stack slots used (`ns` in C).
    pub ns: usize,
    /// Guest slot counter after the scan (`slot` in C).
    pub next_slot: c_int,
}

/// Pass-2 accumulator: the `gp`/`fp`/`sbuf` arrays and counters of
/// `hostcall.c:190-194`, with `GP_OR_STACK` as a method. Capacity
/// checks happen *after* the value (and its slot) has been produced,
/// exactly as the macro expands.
struct MarshalState {
    gp: [u64; GP_ARG_COUNT],
    fp: [u128; FP_ARG_COUNT],
    stack: [u64; STACK_ARG_CAPACITY],
    ngp: usize,
    nfp: usize,
    ns: usize,
}

impl MarshalState {
    fn new(gp: [u64; GP_ARG_COUNT], ngp: usize) -> Self {
        Self {
            gp,
            fp: [0; FP_ARG_COUNT],
            stack: [0; STACK_ARG_CAPACITY],
            ngp,
            nfp: 0,
            ns: 0,
        }
    }

    /// C `GP_OR_STACK(v)` body: GP register while `ngp < 6`, else the
    /// shared stack while `ns < 16`, else silently dropped.
    fn gp_or_stack(&mut self, v: u64) {
        if self.ngp < GP_ARG_COUNT {
            self.gp[self.ngp] = v;
            self.ngp += 1;
        } else if self.ns < STACK_ARG_CAPACITY {
            self.stack[self.ns] = v;
            self.ns += 1;
        }
    }

    /// C float branch body: FP register while `nfp < 8`, else the
    /// shared stack while `ns < 16`, else silently dropped. The slot
    /// value is zero-extended into the 128-bit entry.
    fn fp_or_stack(&mut self, v: u64) {
        if self.nfp < FP_ARG_COUNT {
            self.fp[self.nfp] = v as u128;
            self.nfp += 1;
        } else if self.ns < STACK_ARG_CAPACITY {
            self.stack[self.ns] = v;
            self.ns += 1;
        }
    }

    /// `GP_OR_STACK(guest_stack_slot(cpu.sp, slot++))`: the slot is
    /// read and advanced unconditionally, before any capacity check,
    /// so overflow arguments are dropped but still consume their
    /// guest stack position.
    fn gp_or_stack_slot<S>(&mut self, slot: &mut c_int, read_slot: &mut S)
    where
        S: FnMut(c_int) -> u64,
    {
        let v = read_slot(*slot);
        *slot += 1;
        self.gp_or_stack(v);
    }
}

/// Pass 2 of `try_printf_fp` (`hostcall.c:195-213`): walk the format,
/// pulling each variadic argument from successive Darwin stack slots
/// via `read_slot` (in production, `guest_stack_slot(cpu.sp, _)`),
/// and split them into host GP / FP / stack arguments.
///
/// Precondition (enforced by `try_printf_fp_with`, as by the C gate):
/// `1 <= fixed <= 3` and `cpu_x` holds at least `fixed` entries (in
/// production it is `&cpu.x[..]`, 31 entries). Outside that, this
/// mirrors C's seeding loop with the `i < 6` guard and never indexes
/// out of bounds.
pub fn marshal_printf_fp<S>(fmt: &[u8], fixed: c_int, cpu_x: &[u64], mut read_slot: S) -> MarshaledPrintfFp
where
    S: FnMut(c_int) -> u64,
{
    let mut gp = [0u64; GP_ARG_COUNT];
    // C: for (int i = 0; i < fixed && i < 6; i++) gp[i] = cpu.x[i];
    let seed_end = if fixed <= 0 {
        0
    } else {
        (fixed as usize).min(GP_ARG_COUNT)
    };
    for slot_idx in 0..seed_end {
        gp[slot_idx] = cpu_x.get(slot_idx).copied().unwrap_or(0);
    }
    // C: ngp = fixed (kept in precondition range by the caller).
    let ngp = usize::try_from(fixed).unwrap_or(0);
    let mut state = MarshalState::new(gp, ngp);
    let mut slot: c_int = 0;

    let mut i = 0usize;
    while fmt_byte(fmt, i) != 0 {
        if fmt_byte(fmt, i) != b'%' {
            i += 1;
            continue;
        }
        if fmt_byte(fmt, i + 1) == b'%' {
            i += 2;
            continue;
        }
        let mut j = i + 1;
        while fmt_byte(fmt, j) != 0 && is_flag_byte(fmt_byte(fmt, j)) {
            j += 1;
        }
        if fmt_byte(fmt, j) == b'*' {
            state.gp_or_stack_slot(&mut slot, &mut read_slot);
            j += 1;
        } else {
            while is_digit_byte(fmt_byte(fmt, j)) {
                j += 1;
            }
        }
        if fmt_byte(fmt, j) == b'.' {
            j += 1;
            if fmt_byte(fmt, j) == b'*' {
                state.gp_or_stack_slot(&mut slot, &mut read_slot);
                j += 1;
            } else {
                while is_digit_byte(fmt_byte(fmt, j)) {
                    j += 1;
                }
            }
        }
        while fmt_byte(fmt, j) != 0 && is_length_byte(fmt_byte(fmt, j)) {
            j += 1;
        }
        if fmt_byte(fmt, j) == b'L' {
            j += 1;
        }
        let conv = fmt_byte(fmt, j);
        if conv == 0 {
            break;
        }
        if is_float_conversion(conv) {
            // C: v = guest_stack_slot(cpu.sp, slot++); then capacity.
            let v = read_slot(slot);
            slot += 1;
            state.fp_or_stack(v);
        } else if is_gp_conversion(conv) {
            state.gp_or_stack_slot(&mut slot, &mut read_slot);
        }
        // Unknown conversions consume no slot, as in C.
        i = j + 1;
    }

    MarshaledPrintfFp {
        gp: state.gp,
        fp: state.fp,
        stack: state.stack,
        ngp: state.ngp,
        nfp: state.nfp,
        ns: state.ns,
        next_slot: slot,
    }
}

// ---------------------------------------------------------------------------
// try_printf_fp (hostcall.c:163-219)
// ---------------------------------------------------------------------------

/// `try_printf_fp` with every guest/host interaction injected, so the
/// control flow (gates, untouched-on-false, cpu write-back) is testable
/// without guest memory or a host call:
///
/// - `read_mem(addr, 1)` supplies format bytes (production: `rd_mem`);
/// - `read_slot(idx)` supplies Darwin stack slots (production:
///   a closure over `guest_stack_slot(cpu.sp, _)` with `sp` copied out
///   before the call, exactly the values C would read — `cpu.sp` does
///   not change during the scan);
/// - `host_call` performs the `tl_host_call_fp` call with
///   `fp_out = NULL` semantics and returns its `long` result;
/// - `strip` is production `strip_pac`;
/// - `trace` is the `g_trace_imports` value at the trace point.
///
/// Returns `false` — with `cpu` untouched and no slot read or host
/// call beyond what the failing gate already did — when the name is
/// outside the printf family, `fixed` is outside `1..=3`, the format
/// pointer (`cpu.x[fixed-1]`) is 0, or pass 1 finds no float / a
/// rejected conversion. On success it stores the host result in
/// `cpu.x[0]`, sets `cpu.pc` from (the stripped) `cpu.x[30]` — read
/// after the `x[0]` write, as in C — and returns `true`.
#[allow(clippy::too_many_arguments)]
pub fn try_printf_fp_with<R, S, H, T>(
    cpu: &mut Cpu,
    name: &CStr,
    func: *mut c_void,
    fixed: c_int,
    read_mem: R,
    mut read_slot: S,
    host_call: H,
    strip: T,
    trace: bool,
) -> bool
where
    R: Fn(u64, c_int) -> u64,
    S: FnMut(c_int) -> u64,
    H: FnOnce(*mut c_void, &[u64; GP_ARG_COUNT], &[u128; FP_ARG_COUNT], usize, &[u64; STACK_ARG_CAPACITY], usize) -> i64,
    T: Fn(u64) -> u64,
{
    if !is_printf_fp_family(name) || !(PRINTF_FP_MIN_FIXED..=PRINTF_FP_MAX_FIXED).contains(&fixed) {
        return false;
    }
    let fmtptr = cpu.x[(fixed - 1) as usize];
    if fmtptr == 0 {
        return false;
    }
    let fmt = read_guest_format(fmtptr, read_mem);
    if classify_printf_format(&fmt) != FormatScan::HasFloat {
        return false;
    }
    let marshaled = marshal_printf_fp(&fmt, fixed, &cpu.x, &mut read_slot);
    if trace {
        eprintln!(
            "tl-run: FP variadic host call {} nfp={} ns={}",
            name.to_string_lossy(),
            marshaled.nfp,
            marshaled.ns
        );
    }
    let result = host_call(
        func,
        &marshaled.gp,
        &marshaled.fp,
        marshaled.nfp,
        &marshaled.stack,
        marshaled.ns,
    );
    cpu.x[0] = result as u64;
    cpu.pc = strip(cpu.x[30]);
    true
}

/// Port of `try_printf_fp` (`hostcall.c:163-219`): if `name` is a
/// printf-family function whose format (in `cpu.x[fixed-1]`) contains
/// a float conversion, re-marshal the Darwin stack varargs and call
/// the host function `func` via `tl_host_call_fp`, then write the
/// result to `cpu.x[0]` and return to the stripped link register.
/// Otherwise return `false` with `cpu` untouched so the caller falls
/// through to its generic variadic path (`hostcall.c:2098`).
pub fn try_printf_fp(cpu: &mut Cpu, name: &CStr, func: *mut c_void, fixed: c_int) -> bool {
    let sp = cpu.sp;
    // SAFETY: plain C bool global owned by memory.c; read once here,
    // written by main() at startup before any guest call.
    let trace = unsafe { g_trace_imports };
    try_printf_fp_with(
        cpu,
        name,
        func,
        fixed,
        |addr: u64, size: c_int| -> u64 {
            // SAFETY: raw guest address/size, exactly as C passes them.
            unsafe { rd_mem(addr, size) }
        },
        |idx: c_int| -> u64 { guest_stack_slot(sp, idx) },
        |func: *mut c_void,
         gp: &[u64; GP_ARG_COUNT],
         fp: &[u128; FP_ARG_COUNT],
         nfp: usize,
         stack: &[u64; STACK_ARG_CAPACITY],
         ns: usize|
         -> i64 {
            // SAFETY: fp/stack are live arrays for the call; gp values
            // are bit-for-bit the guest registers/slots, cast to the
            // C `long` parameters; fp_out is NULL, as in C.
            unsafe {
                tl_host_call_fp(
                    func,
                    gp[0] as i64,
                    gp[1] as i64,
                    gp[2] as i64,
                    gp[3] as i64,
                    gp[4] as i64,
                    gp[5] as i64,
                    fp.as_ptr(),
                    nfp as i64,
                    stack.as_ptr(),
                    ns as i64,
                    ptr::null_mut(),
                )
            }
        },
        strip_pac,
        trace,
    )
}

/// `try_printf_fp` against this thread's mirrored `CPU` (the C global
/// `cpu`): the form the `hostcall.c:2098` call site will use once the
/// storage is unified (see TODOs).
pub fn try_printf_fp_current(name: &CStr, func: *mut c_void, fixed: c_int) -> bool {
    CPU.with(|cpu| try_printf_fp(&mut cpu.borrow_mut(), name, func, fixed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::ffi::CString;
    use std::ptr;
    use std::rc::Rc;

    /// One recorded host-call invocation from `try_with_fake`.
    #[derive(Clone, Copy, Debug)]
    struct Recorded {
        func: usize,
        gp: [u64; GP_ARG_COUNT],
        fp: [u128; FP_ARG_COUNT],
        nfp: usize,
        stack: [u64; STACK_ARG_CAPACITY],
        ns: usize,
    }

    /// Run `try_printf_fp_with` against a fake guest format placed at
    /// `base`, fake slots `0x9000 + idx`, and a recording host call
    /// returning `host_ret`. `reads` counts `read_mem` calls.
    #[allow(clippy::too_many_arguments)]
    fn try_with_fake(
        cpu: &mut Cpu,
        name: &CStr,
        fixed: c_int,
        fmt_at_base: &[u8],
        base: u64,
        recorded: &Rc<RefCell<Vec<Recorded>>>,
        reads: &Rc<Cell<usize>>,
        host_ret: i64,
    ) -> bool {
        let bytes: Vec<u8> = fmt_at_base.to_vec();
        let reads2 = reads.clone();
        let read_mem = move |addr: u64, _size: c_int| -> u64 {
            reads2.set(reads2.get() + 1);
            if addr < base || addr - base >= bytes.len() as u64 {
                0
            } else {
                bytes[(addr - base) as usize] as u64
            }
        };
        let recorded2 = recorded.clone();
        try_printf_fp_with(
            cpu,
            name,
            0xDEAD as *mut c_void,
            fixed,
            read_mem,
            |idx: c_int| -> u64 { 0x9000u64 + idx as u64 },
            move |func: *mut c_void,
                  gp: &[u64; GP_ARG_COUNT],
                  fp: &[u128; FP_ARG_COUNT],
                  nfp: usize,
                  stack: &[u64; STACK_ARG_CAPACITY],
                  ns: usize|
             -> i64 {
                recorded2.borrow_mut().push(Recorded {
                    func: func as usize,
                    gp: *gp,
                    fp: *fp,
                    nfp,
                    stack: *stack,
                    ns,
                });
                host_ret
            },
            |a: u64| -> u64 { a },
            false,
        )
    }

    fn slot_value(idx: c_int) -> u64 {
        0x1000u64 + idx as u64
    }

    // -- variadic_fixed -------------------------------------------------

    #[test]
    fn variadic_fixed_table_hits_and_miss() {
        let cases: &[(&str, c_int)] = &[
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
        assert_eq!(cases.len(), VARIADIC_FIXED.len());
        for &(name, fixed) in cases {
            let cname = CString::new(name).unwrap();
            let (canonical, got) = variadic_fixed(&cname).unwrap();
            assert_eq!(canonical.to_bytes(), name.as_bytes(), "canonical for {name}");
            assert_eq!(got, fixed, "fixed for {name}");
        }
        let puts = CString::new("puts").unwrap();
        assert!(variadic_fixed(&puts).is_none());
        let empty = CString::new("").unwrap();
        assert!(variadic_fixed(&empty).is_none());
    }

    #[test]
    fn variadic_fixed_c_hit_miss_and_untouched_out_param() {
        let name = CString::new("snprintf").unwrap();
        let mut fixed: c_int = -1;
        let canonical = unsafe { variadic_fixed_c(name.as_ptr(), &mut fixed) };
        assert!(!canonical.is_null());
        assert_eq!(fixed, 3);
        // SAFETY: canonical is a static NUL-terminated table string.
        assert_eq!(unsafe { CStr::from_ptr(canonical) }.to_bytes(), b"snprintf");

        let missing = CString::new("puts").unwrap();
        let mut fixed: c_int = 777;
        let canonical = unsafe { variadic_fixed_c(missing.as_ptr(), &mut fixed) };
        assert!(canonical.is_null());
        assert_eq!(fixed, 777, "a miss must leave *fixed untouched, as in C");

        // Defensive only (C would crash in strcmp on NULL).
        let mut fixed: c_int = 5;
        assert!(unsafe { variadic_fixed_c(ptr::null(), &mut fixed) }.is_null());
        assert_eq!(fixed, 5);
    }

    #[test]
    fn printf_family_is_narrower_than_variadic_table() {
        for name in ["printf", "fprintf", "sprintf", "snprintf", "dprintf"] {
            let cname = CString::new(name).unwrap();
            assert!(is_printf_fp_family(&cname), "{name}");
        }
        // In variadic_fixed (so try is attempted, fixed in 1..=3 gate
        // range for wprintf) but NOT in the try_printf_fp family.
        for name in ["wprintf", "fwprintf", "swprintf", "printf_chk", "__printf_chk", "puts"] {
            let cname = CString::new(name).unwrap();
            assert!(!is_printf_fp_family(&cname), "{name}");
        }
        let wprintf = CString::new("wprintf").unwrap();
        assert_eq!(variadic_fixed(&wprintf).unwrap().1, 1);
    }

    // -- guest_stack_slot ------------------------------------------------

    #[test]
    fn guest_stack_slot_with_miss_reads_nothing() {
        let value = guest_stack_slot_with(
            0x1000,
            2,
            |addr: u64, size: u64| -> bool {
                assert_eq!((addr, size), (0x1010, 8));
                false
            },
            |_addr: u64| -> u64 { panic!("read64 must not be called on a region miss") },
        );
        assert_eq!(value, 0);
    }

    #[test]
    fn guest_stack_slot_with_hit_and_wrapping_addresses() {
        let mut seen = Vec::new();
        let make = |sp: u64, idx: c_int, seen: &mut Vec<u64>| {
            guest_stack_slot_with(
                sp,
                idx,
                |addr: u64, size: u64| -> bool {
                    assert_eq!(size, 8);
                    seen.push(addr);
                    true
                },
                |addr: u64| -> u64 { addr ^ 0xFF },
            )
        };
        assert_eq!(make(0x1000, 0, &mut seen), 0x1000 ^ 0xFF);
        assert_eq!(make(0x1000, 3, &mut seen), 0x1018 ^ 0xFF);
        // Negative idx sign-extends through (uint64_t)idx, as in C.
        assert_eq!(make(0x1000, -1, &mut seen), 0x0FF8 ^ 0xFF);
        // sp + idx*8 wraps unsigned.
        assert_eq!(make(u64::MAX - 8, 2, &mut seen), 8 ^ 0xFF);
        assert_eq!(seen, vec![0x1000, 0x1018, 0x0FF8, 8]);
    }

    // -- read_guest_format ----------------------------------------------

    #[test]
    fn read_guest_format_stops_after_first_nul() {
        let guest: Vec<u8> = b"ab%f\0later bytes in guest memory".to_vec();
        let base = 0x2000u64;
        let reads = Rc::new(Cell::new(0usize));
        let reads2 = reads.clone();
        let fmt = read_guest_format(base, move |addr: u64, size: c_int| -> u64 {
            assert_eq!(size, 1);
            reads2.set(reads2.get() + 1);
            guest[(addr - base) as usize] as u64
        });
        assert_eq!(&fmt[..5], b"ab%f\0");
        assert_eq!(fmt[5], 0);
        assert_eq!(reads.get(), 5);
    }

    #[test]
    fn read_guest_format_truncates_at_2000_bytes() {
        let base = 0x2000u64;
        let reads = Rc::new(Cell::new(0usize));
        let reads2 = reads.clone();
        let fmt = read_guest_format(base, move |_addr: u64, _size: c_int| -> u64 {
            reads2.set(reads2.get() + 1);
            b'x' as u64 // never NUL: the 2000-byte bound must stop the copy
        });
        assert_eq!(reads.get(), 2000);
        assert_eq!(fmt[1999], b'x');
        assert_eq!(fmt[2000], 0, "C truncates with fmt[fi] = 0 at fi == 2000");
    }

    // -- classify_printf_format (pass 1) ---------------------------------

    #[test]
    fn classify_float_and_gate_quirks() {
        use FormatScan::*;
        let cases: Vec<(&[u8], FormatScan)> = vec![
            (b"%f", HasFloat),
            (b"%F %e %G %a %A %E %g", HasFloat),
            (b"plain text, no conversions", NoFloat),
            (b"%%f", NoFloat),       // %% skipped as a pair; f is literal
            (b"%%%%f", NoFloat),     // two escaped percents, then literal f
            (b"hello %% %d", NoFloat),
            (b"%d %d", NoFloat),
            (b"%n %p %s %c", NoFloat),
            (b"%-+#0'012.3e", HasFloat), // every flag char, width, precision
            (b"%*.*f", HasFloat),
            (b"%hf", HasFloat),      // h length is fine for float
            (b"%llf", HasFloat),
            (b"%jZf", NoFloat),      // j is length, Z is unknown conversion
            (b"%Ld", NoFloat),       // L rejects only with a float conversion
            (b"%Lf", Rejected),
            (b"%hLf", Rejected),
            (b"%Lf %f", Rejected),   // abort discards the whole call
            (b"%Lhf", NoFloat),      // L consumed, h is the unknown conversion
            (b"%2$f", Rejected),     // positional after width digits
            (b"%$f", Rejected),      // positional with empty width
            (b"%.*$f", Rejected),    // positional $ immediately after * precision
            (b"%.*2$f", NoFloat),    // quirk: $ after precision *digits* is not seen;
                                     // '2' is the unknown conversion, $f is literal
            (b"%5.2$3f", Rejected),  // positional after precision digits
            (b"%f %2$s", Rejected),  // bad anywhere aborts, even after hasf
            (b"%2$", Rejected),      // bad is checked before end-of-string
            (b"%", NoFloat),         // truncated conversions just end the scan
            (b"%5", NoFloat),
            (b"%5.", NoFloat),
            (b"%L", NoFloat),
            (b"%*5f", NoFloat),      // * width: digits NOT consumed; 5 is conv
            (b"%qf", NoFloat),       // unknown conv q, then literal f
            (b"abc%", NoFloat),
            (b"%'", NoFloat),        // apostrophe flag, then truncation
        ];
        for (fmt, expected) in cases {
            assert_eq!(
                classify_printf_format(fmt),
                expected,
                "format {:?}",
                String::from_utf8_lossy(fmt)
            );
        }
    }

    // -- marshal_printf_fp (pass 2) --------------------------------------

    #[test]
    fn marshal_splits_gp_and_fp_in_format_order() {
        let mut cpu_x = [0u64; 31];
        cpu_x[0] = 0xF000;
        let m = marshal_printf_fp(b"%d %f %s %g\0", 1, &cpu_x, slot_value);
        assert_eq!(m.gp, [0xF000, slot_value(0), slot_value(2), 0, 0, 0]);
        assert_eq!(m.fp[0], slot_value(1) as u128);
        assert_eq!(m.fp[1], slot_value(3) as u128);
        assert_eq!(m.nfp, 2);
        assert_eq!(m.ns, 0);
        assert_eq!(m.ngp, 3);
        assert_eq!(m.next_slot, 4);
    }

    #[test]
    fn marshal_star_width_and_precision_consume_gp_first() {
        let mut cpu_x = [0u64; 31];
        cpu_x[0] = 0xF000;
        cpu_x[1] = 0xF001;
        cpu_x[2] = 0xF002;
        // snprintf shape: fixed=3, then width *, precision *, %f, %%, %d.
        let m = marshal_printf_fp(b"%*.*f%%%d\0", 3, &cpu_x, slot_value);
        assert_eq!(
            m.gp,
            [0xF000, 0xF001, 0xF002, slot_value(0), slot_value(1), slot_value(3)]
        );
        assert_eq!(m.fp[0], slot_value(2) as u128);
        assert_eq!(m.nfp, 1);
        assert_eq!(m.ns, 0);
        assert_eq!(m.next_slot, 4, "%% consumes no slot");
    }

    #[test]
    fn marshal_gp_overflow_goes_to_stack_but_float_still_gets_register() {
        let cpu_x = [0xF000u64; 31];
        // fixed=3: GP varargs fill gp[3..6], next GP spills to stack[0],
        // the float still lands in fp[0], the last GP spills to stack[1].
        let m = marshal_printf_fp(b"%d%d%d%d%f%d\0", 3, &cpu_x, slot_value);
        assert_eq!(m.gp[3], slot_value(0));
        assert_eq!(m.gp[4], slot_value(1));
        assert_eq!(m.gp[5], slot_value(2));
        assert_eq!(m.stack[0], slot_value(3));
        assert_eq!(m.fp[0], slot_value(4) as u128);
        assert_eq!(m.stack[1], slot_value(5));
        assert_eq!(m.nfp, 1);
        assert_eq!(m.ns, 2);
        assert_eq!(m.next_slot, 6);
    }

    #[test]
    fn marshal_fp_overflow_goes_to_shared_stack() {
        let cpu_x = [0xF000u64; 31];
        let m = marshal_printf_fp(b"%f%f%f%f%f%f%f%f%f\0", 1, &cpu_x, slot_value);
        assert_eq!(m.nfp, 8);
        for i in 0..8 {
            assert_eq!(m.fp[i], slot_value(i as c_int) as u128);
        }
        assert_eq!(m.stack[0], slot_value(8), "9th float spills to stack");
        assert_eq!(m.ns, 1);
        assert_eq!(m.next_slot, 9);
    }

    #[test]
    fn marshal_dropped_arguments_still_advance_slot() {
        let cpu_x = [0xF000u64; 31];
        let mut fmt: Vec<u8> = Vec::new();
        for _ in 0..20 {
            fmt.extend_from_slice(b"%d");
        }
        fmt.extend_from_slice(b"%f\0");
        let m = marshal_printf_fp(&fmt, 3, &cpu_x, slot_value);
        // GP: slots 0..2 in registers, slots 3..18 on the stack (16),
        // slot 19 dropped; the float is slot 20 despite the drops.
        assert_eq!(m.ngp, 6);
        assert_eq!(m.ns, 16);
        assert_eq!(m.stack[0], slot_value(3));
        assert_eq!(m.stack[15], slot_value(18));
        assert_eq!(m.fp[0], slot_value(20) as u128);
        assert_eq!(m.next_slot, 21);
    }

    #[test]
    fn marshal_unknown_conversions_consume_no_slot() {
        let cpu_x = [0xF000u64; 31];
        // q, C, m are unknown to pass 2; only %f and %d consume slots.
        let m = marshal_printf_fp(b"%q %f %C %m %d\0", 1, &cpu_x, slot_value);
        assert_eq!(m.fp[0], slot_value(0) as u128);
        assert_eq!(m.gp[1], slot_value(1));
        assert_eq!(m.next_slot, 2);
    }

    #[test]
    fn marshal_length_and_l_are_skipped_as_in_c_pass2() {
        let cpu_x = [0xF000u64; 31];
        // Direct pass-2 behaviour (unreachable via try_printf_fp because
        // pass 1 rejects %Lf): L is skipped, %Ld still takes a GP slot.
        let m = marshal_printf_fp(b"%Ld %Lf %lf\0", 1, &cpu_x, slot_value);
        assert_eq!(m.gp[1], slot_value(0));
        assert_eq!(m.fp[0], slot_value(1) as u128);
        assert_eq!(m.fp[1], slot_value(2) as u128);
        assert_eq!(m.next_slot, 3);
    }

    // -- try_printf_fp_with ----------------------------------------------

    #[test]
    fn try_printf_fp_success_calls_host_and_returns_via_link_register() {
        let recorded = Rc::new(RefCell::new(Vec::new()));
        let reads = Rc::new(Cell::new(0usize));
        let mut cpu = Cpu::new();
        cpu.x[0] = 0x5000; // format pointer for fixed=1
        cpu.x[30] = 0xABCD_0000_0001_2345;
        cpu.sp = 0x8000;
        cpu.pc = 0x777;
        let printf = CString::new("printf").unwrap();
        let ok = try_with_fake(
            &mut cpu,
            &printf,
            1,
            b"%d %f\0",
            0x5000,
            &recorded,
            &reads,
            -7,
        );
        assert!(ok);
        assert_eq!(reads.get(), 6, "format copy stops after the NUL");
        let calls = recorded.borrow();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.func, 0xDEAD);
        assert_eq!(call.gp, [0x5000, 0x9000, 0, 0, 0, 0]);
        assert_eq!(call.fp[0], 0x9001u128);
        assert_eq!((call.nfp, call.ns), (1, 0));
        assert_eq!(cpu.x[0], (-7i64) as u64, "long result cast to u64");
        assert_eq!(cpu.pc, 0x0000_0000_0001_2345, "identity strip here");
        assert_eq!(cpu.x[30], 0xABCD_0000_0001_2345, "link register intact");
        assert_eq!(cpu.sp, 0x8000);
    }

    #[test]
    fn try_printf_fp_snprintf_reads_format_from_x2() {
        let recorded = Rc::new(RefCell::new(Vec::new()));
        let reads = Rc::new(Cell::new(0usize));
        let mut cpu = Cpu::new();
        cpu.x[0] = 0xA000; // destination buffer (fixed arg 0)
        cpu.x[1] = 0x40; // size (fixed arg 1)
        cpu.x[2] = 0x5000; // format (fixed arg 2, fixed=3)
        cpu.x[30] = 0x10040;
        let snprintf = CString::new("snprintf").unwrap();
        let ok = try_with_fake(
            &mut cpu,
            &snprintf,
            3,
            b"%*.*f\0",
            0x5000,
            &recorded,
            &reads,
            42,
        );
        assert!(ok);
        let calls = recorded.borrow();
        assert_eq!(calls[0].gp, [0xA000, 0x40, 0x5000, 0x9000, 0x9001, 0]);
        assert_eq!(calls[0].fp[0], 0x9002u128);
        assert_eq!(cpu.x[0], 42);
        assert_eq!(cpu.pc, 0x10040);
    }

    #[test]
    fn try_printf_fp_false_paths_leave_cpu_untouched_and_skip_host() {
        // (name, fixed, fmtptr register setup via x[fixed-1] value,
        //  format bytes, expect format reads)
        let printf = CString::new("printf").unwrap();
        let snprintf = CString::new("snprintf").unwrap();
        let puts = CString::new("puts").unwrap();
        let wprintf = CString::new("wprintf").unwrap();

        // Each case: (name, fixed, x[fixed-1] if in range, fmt, reads)
        let mut cases: Vec<(&CStr, c_int, u64, &[u8], usize)> = Vec::new();
        cases.push((&puts, 1, 0x5000, b"%f\0", 0)); // family miss: no read
        cases.push((&wprintf, 1, 0x5000, b"%f\0", 0)); // wprintf not in family
        cases.push((&printf, 0, 0x5000, b"%f\0", 0)); // fixed < 1
        cases.push((&snprintf, 4, 0x5000, b"%f\0", 0)); // fixed > 3
        cases.push((&printf, 1, 0, b"%f\0", 0)); // null format pointer
        cases.push((&printf, 1, 0x5000, b"%d %%f\0", 7)); // no float conversion
        cases.push((&printf, 1, 0x5000, b"%2$f\0", 5)); // positional reject
        cases.push((&printf, 1, 0x5000, b"%Lf\0", 4)); // %Lf reject
        cases.push((&printf, 1, 0x5000, b"%f %2$s\0", 8)); // late reject wins

        for (name, fixed, fmtptr, fmt, want_reads) in cases {
            let recorded = Rc::new(RefCell::new(Vec::new()));
            let reads = Rc::new(Cell::new(0usize));
            let mut cpu = Cpu::new();
            cpu.x[0] = 0xAAAA;
            cpu.x[1] = 0xBBBB;
            cpu.x[2] = 0xCCCC;
            cpu.x[3] = 0xDDDD;
            cpu.x[30] = 0x1234_5678;
            cpu.sp = 0x8000;
            cpu.pc = 0x777;
            if (1..=3).contains(&fixed) {
                cpu.x[(fixed - 1) as usize] = fmtptr;
            }
            let before = cpu.clone();
            let ok = try_with_fake(&mut cpu, name, fixed, fmt, 0x5000, &recorded, &reads, 0);
            assert!(!ok, "name={:?} fixed={fixed}", name.to_string_lossy());
            assert_eq!(cpu.x, before.x, "x must be untouched on false");
            assert_eq!(cpu.sp, before.sp);
            assert_eq!(cpu.pc, before.pc);
            assert!(recorded.borrow().is_empty(), "host must not be called");
            assert_eq!(reads.get(), want_reads, "fixed={fixed} fmt={fmt:?}");
        }
    }
}
