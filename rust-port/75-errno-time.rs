// Slice 75: errno pass-through, time/random pass-through, and `svc_emulate`.
//
// C sources ported:
// - `src/interp.c:45-54` — `svc_emulate()` (macOS BSD syscall trap: number in
//   `x16`, arguments in `x0...`), plus its SVC call site at `src/interp.c:122`.
// - `src/hostcall.c:1635-2194` — `host_call_dispatch()`, errno/time/random
//   excerpts only: `sysctlbyname` synthetic at `:1708-1728`, `mmap` synthetic
//   at `:1792-1813`, and the generic pass-through tail at `:2174-2193`.
// - `src/hostcall.c:71-136` — `resolve_symbol()`, insofar as it binds the
//   guest's `___error` import to the host `__error` (one leading `_` stripped
//   at `:73`, then `libSystem`/`RTLD_DEFAULT` `dlsym` at `:102-127`).
// - `src/tl.h:10,61-63` — `<errno.h>` and the `Cpu` layout.
//
// Audit result (what is intercepted vs pass-through, in current C):
// - errno: PASS-THROUGH. There is no `__error`/`_errno` intercept in
//   `hostcall.c` or `interp.c`, and no guest errno cell anywhere in these
//   files. Guest `___error` resolves to host `__error`, so `(*__error())` in
//   guest code reads/writes the host thread's TLS errno cell directly. The
//   only errno *writes* in `host_call_dispatch` are three synthetic-failure
//   assignments to host `errno`: `sysctlbyname` unknown-name `ENOENT`
//   (`hostcall.c:1719`), short-buffer `ENOMEM` (`:1722`), and `mmap`
//   `MAP_FIXED` overlap `EINVAL` (`:1808`) — each paired with return `-1`.
//   Nothing captures, saves, restores, or commits errno at any boundary.
// - time: PASS-THROUGH. No intercept for `time`, `clock_gettime`, or
//   `gettimeofday` (nor `clock`/`mach_absolute_time`/`nanosleep`) exists in
//   either file: none matches `math_fp_nargs`, `variadic_fixed`, or any
//   `strcmp` row, so each reaches the generic tail (`:2191`), which calls
//   the host function with guest `x0...x5`/stack args unchecked and copies
//   the host return to `x0`. Pointer args (`*tloc`, `*ts`, `*tv`) are guest
//   addresses handed straight to the host — correct only under the same
//   identity-mapped model every other pass-through call relies on.
// - random: PASS-THROUGH. Same generic-tail path for `arc4random`,
//   `arc4random_buf`, `arc4random_uniform`, and `getentropy`; buffer
//   arguments are guest addresses written by the host call directly. No
//   seeding, filtering, or synthesis in tl.
// - svc: INTERCEPTED, narrowly. `svc_emulate` implements only SYS_exit (1),
//   SYS_read (3), and SYS_write (4). Time/random traps have no case and hit
//   the default: diagnostic to stderr, return `-1`, interpreter exits 126.
//   read/write set `cpu.C` from `r < 0` only; host errno is set implicitly
//   by the host `read`/`write` and never touched explicitly by tl.
//
// TODOs (integration):
// - TODO(agents-next/46): guest errno fidelity is NOT implemented here —
//   this port preserves current host-cell behaviour, clobber window and
//   all. The spec (`agents-next/46-errno-sync.md`) requires: a guest errno
//   cell (`int` at TCB `+0x08`), interception of `___error` in
//   `resolve_symbol` + `host_call_dispatch`, capture-host-errno-at-return,
//   and per-class commit (§3.4: svc read/write NEG1-class + `ENOSYS` on the
//   svc default, `sysctlbyname`/`mmap` synthetic writes become guest-cell
//   writes). When that lands, `read_host_errno`/`write_host_errno` below are
//   the transport-side helpers and the synthetic writers must move cells.
//   Do not wire the dormant `src/trampoline.h:118` `guest_errno_ptr` hook
//   for this (46 §3.6: it is one process-wide pointer, wrong shape).
// - Merge the locally defined `Cpu`/`CPU` and the `extern "C"` block with
//   the shared definitions from the other slices; slice 09
//   (`09-interp-hint-sys.rs`) already ports this same `svc_emulate` — dedupe
//   at integration and keep exactly one copy.
// - Hook `svc_emulate` from the interpreter loop at the C `interp.c:122`
//   position (SVC mask `0xFFE0001F == 0xD4000001`): negative result ->
//   `return 126`, else advance PC. The `sysctlbyname`/`mmap` intercepts
//   stay with the hostcall slice; only their errno side-effect is ported
//   here (`fail_synthetic`).

use std::cell::RefCell;
use std::ffi::c_void;
use std::io::{self, Write};
use std::os::raw::c_int;

/// Host libc calls used by the C code, declared directly (no libc crate).
/// `__error` is the Darwin spelling of the errno accessor: C's
/// `errno` macro is `(*__error())`, so reading/writing through the returned
/// pointer is byte-for-byte the C semantics `tl.h` gets from `<errno.h>`.
/// `read`/`write` return `ssize_t` (`isize` here); `exit` is noreturn.
extern "C" {
    fn __error() -> *mut c_int;
    fn exit(status: c_int) -> !;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
}

// ---- host errno (pass-through, exactly as in C) ---------------------------
// Darwin errno numbering is arch-independent `sys/errno.h` numbering (both
// host and guest are Darwin libSystem), so no value translation applies —
// the same conclusion agents-next/46 §3.4 records for its future cell.

pub const ENOENT: c_int = 2;
pub const ENOMEM: c_int = 12;
pub const EINVAL: c_int = 22;

/// Address of the host thread's errno cell. Every guest `errno` access today
/// lands here: `resolve_symbol` binds guest `___error` to this host symbol
/// and nothing in `host_call_dispatch` intercepts it. TODO(agents-next/46):
/// this must eventually return the guest cell (`tcb + 0x08`) instead; until
/// then guest code shares — and can be clobbered through — host TLS errno.
pub fn host_errno_ptr() -> *mut c_int {
    // SAFETY: `__error` always returns a valid pointer to the calling
    // thread's errno cell.
    unsafe { __error() }
}

/// Current host errno (`*__error()`). tl-internal code in C reads the macro
/// directly; callers here get the identical value.
pub fn read_host_errno() -> c_int {
    // SAFETY: see `host_errno_ptr`.
    unsafe { *__error() }
}

/// Overwrite host errno (`errno = v`). Only the three synthetic sites ported
/// in `fail_synthetic` below do this in C; generic pass-through calls never
/// touch it explicitly (the host callee sets it, the guest reads it later).
pub fn write_host_errno(value: c_int) {
    // SAFETY: see `host_errno_ptr`.
    unsafe { *__error() = value }
}

/// Guest return value for the synthetic failures: C writes `(uint64_t)-1`
/// to `x0` (and `strip_pac(x30)` to `pc`; the PC half stays at the
/// `sysctlbyname`/`mmap` call sites in the hostcall slice).
pub const SYNTHETIC_FAIL_RETURN: u64 = u64::MAX;

/// Port of the errno side-effect of the three synthetic-failure sites in
/// `host_call_dispatch`: write the named code to host errno, return `-1`.
///   - `sysctlbyname` unknown name (`hostcall.c:1719`): `ENOENT`
///   - `sysctlbyname` short buffer (`hostcall.c:1722`): `ENOMEM`
///   - `mmap` MAP_FIXED overlap (`hostcall.c:1808`): `EINVAL`
/// Success paths at those sites write nothing, preserving whatever host
/// errno already holds — as in C. TODO(agents-next/46): these become
/// guest-cell writes (`TL_ERRNO_SET`) once the cell exists.
pub fn fail_synthetic(code: c_int) -> u64 {
    write_host_errno(code);
    SYNTHETIC_FAIL_RETURN
}

// ---- pass-through classification ------------------------------------------
// These tables document the audit; they are NOT allow-lists consulted by the
// C code. Any libSystem name absent from `host_call_dispatch`'s intercept
// rows takes the same generic tail (`hostcall.c:2191`). The tables exist so
// integration can assert "time/random/errno really are pass-through" and so
// a future intercept (46's `__error`, or any clock virtualization) has one
// obvious place to be added — before the generic tail, matching C ordering.

/// Time functions with no intercept in `hostcall.c`/`interp.c` today.
/// `clock_gettime`/`gettimeofday` pointer args pass through unchecked.
pub const TIME_PASSTHROUGH_NAMES: &[&str] = &["time", "clock_gettime", "gettimeofday"];

/// Randomness functions with no intercept today. `arc4random_buf`/
/// `getentropy` write into guest-address buffers via the identity mapping.
pub const RANDOM_PASSTHROUGH_NAMES: &[&str] = &[
    "arc4random",
    "arc4random_buf",
    "arc4random_uniform",
    "getentropy",
];

/// Errno spellings. The live one is `__error` (Mach-O `___error` with one
/// leading underscore stripped by `resolve_symbol`, `hostcall.c:73`); the
/// C code has no `strcmp` row for any spelling, so all bind pass-through.
/// `_error`/`errno` are the defensive spellings agents-next/46 §3.2 lists
/// for its future intercept; an `_errno` *data* bind is 46's open caveat.
pub const ERRNO_PASSTHROUGH_NAMES: &[&str] = &["__error", "_error", "errno"];

/// Names whose hostcall intercept can write host errno on a synthetic
/// failure path (`fail_synthetic`): the intercept itself is ported with the
/// hostcall slice, only its errno side-effect lives here.
pub const SYNTHETIC_ERRNO_WRITER_NAMES: &[&str] = &["sysctlbyname", "mmap"];

/// True if `name` equals a table entry, or equals one after stripping a
/// single leading `_` (mirroring `resolve_symbol`'s Mach-O underscore
/// strip; this makes `___error` match `__error` as in C).
fn name_in(name: &str, table: &[&str]) -> bool {
    table.contains(&name)
        || name
            .strip_prefix('_')
            .is_some_and(|stripped| table.contains(&stripped))
}

/// `time`/`clock_gettime`/`gettimeofday`: pass-through (generic tail).
pub fn is_time_passthrough(name: &str) -> bool {
    name_in(name, TIME_PASSTHROUGH_NAMES)
}

/// `arc4random` family / `getentropy`: pass-through (generic tail).
pub fn is_random_passthrough(name: &str) -> bool {
    name_in(name, RANDOM_PASSTHROUGH_NAMES)
}

/// `__error` and friends: pass-through to the host cell (see module TODO).
pub fn is_errno_passthrough(name: &str) -> bool {
    name_in(name, ERRNO_PASSTHROUGH_NAMES)
}

/// `sysctlbyname`/`mmap`: intercepted synthetics that may write host errno
/// on failure (`fail_synthetic`); all other outcomes preserve it.
pub fn is_synthetic_errno_writer(name: &str) -> bool {
    name_in(name, SYNTHETIC_ERRNO_WRITER_NAMES)
}

// ---- guest CPU state (svc needs only x/pc/C; full layout per `tl.h:61`) ---

/// Guest CPU state. Mirrors `Cpu` in `src/tl.h:61`; `simd` is C's `v[32][2]`
/// (the flag field keeps the name `v`, so vectors are renamed). A fresh
/// value is all-zero, matching the zero-initialised C thread-local.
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

// ---- svc_emulate (`interp.c:45-54`) ----------------------------------------

/// `x16` syscall-class mask: strips the macOS class bits (`0x2000000` =
/// UNIX) from the trap number, exactly as C's `& 0x00FFFFFFULL`.
pub const SYSCALL_NR_MASK: u64 = 0x00FF_FFFF;
pub const SYS_EXIT: u64 = 1;
pub const SYS_READ: u64 = 3;
pub const SYS_WRITE: u64 = 4;

/// Port of `svc_emulate`. Returns 0 on handled read/write, -1 otherwise
/// (which the `interp.c:122` call site turns into interpreter exit 126).
/// SYS_exit never returns. read/write buffers pass to the host unchecked as
/// raw guest addresses, set `x0` to the sign-extended host return and the
/// C flag to `r < 0`, and touch nothing else — N/Z/V untouched, and host
/// errno only as modified inside the host `read`/`write` call itself. The
/// default branch writes no errno (no `ENOSYS` in current C; that is
/// agents-next/46 §3.4's future NEG1-class change).
pub fn svc_emulate(cpu: &mut Cpu) -> i32 {
    let nr = cpu.x[16] & SYSCALL_NR_MASK;
    match nr {
        SYS_EXIT => {
            // C: `exit((int)cpu.x[0])` — truncated to `int`, noreturn, and
            // notably WITHOUT the atexit drain that `host_call_dispatch`'s
            // `exit` intercept performs. Preserved as-is.
            // SAFETY: `exit` does not return.
            unsafe { exit(cpu.x[0] as c_int) }
        }
        SYS_WRITE => {
            // SAFETY: pointer/size are the guest's x1/x2, passed through to
            // host `write` exactly as C passes them.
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

/// `svc_emulate` against this thread's C-mirroring CPU (mirrors the C
/// global `cpu`; prefer the explicit-`&mut Cpu` form). Slice 09 has the
/// same wrapper; integration dedupes.
pub fn svc_emulate_current() -> i32 {
    CPU.with(|cpu| svc_emulate(&mut cpu.borrow_mut()))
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
