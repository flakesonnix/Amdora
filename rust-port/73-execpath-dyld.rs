//! Slice 73: executable-path and dyld image queries (`NSGetExecutablePath`,
//! `dyld_get_image_name` / `dyld_get_image_header` /
//! `dyld_get_image_vmaddr_slide`, `dyld_image_count`, and the
//! `proc_pidpath` own-process emulation) in `host_call_dispatch`.
//!
//! C sources ported:
//! - `src/hostcall.c:1676-1682` — `NSGetExecutablePath` intercept.
//! - `src/hostcall.c:1683-1686` — `dyld_get_image_name` intercept.
//! - `src/hostcall.c:1687-1690` — `dyld_get_image_header` intercept.
//! - `src/hostcall.c:1691-1694` — `dyld_get_image_vmaddr_slide` intercept.
//! - `src/hostcall.c:1695-1698` — `dyld_image_count` intercept.
//! - `src/hostcall.c:1699-1707` — `proc_pidpath` own-process intercept.
//! - Storage referenced (definitions stay C-owned, see TODOs):
//!   `src/hostcall.c:68-70` (`g_guest_exec_path = NULL`,
//!   `g_guest_image_actual = 0`, `g_dep_images_count = 0`), declared in
//!   `src/tl.h:96-97,126`; `g_slide` defined `src/loader.c:9`, declared
//!   `src/tl.h:109`.
//! - Assignment sites (context only, not ported): `src/main.c:111-112`
//!   sets `g_guest_exec_path = realpath(path) ?: strdup(path)` and
//!   `g_guest_image_actual = g_image_actual` once, after `map_guest()`
//!   and before deps load; `src/loader.c:260-262` computes the main
//!   image slide; `src/loader.c:442` (`dep_phase1`) increments
//!   `g_dep_images_count` per successfully mapped dependency. The
//!   loader snapshot/restore (`loader.c:406-432`) saves and restores
//!   `g_slide` / `g_image_actual` around each dep but does *not* carry
//!   `g_dep_images_count`, so the count is monotonic across deps.
//! - `src/tl.h:56-58,61-63` — the `strip_pac` wrapper (backed by
//!   `strip_pac_impl`, `src/memory.c:181`) and the `Cpu` layout.
//!
//! Underscore quirk (preserved deliberately, do not "clean up"):
//! - The `_Block_copy` / `dispatch_*` block just above these rows
//!   (`hostcall.c:1636-1675`) matches against `bn`, the dispatch name
//!   with *one* leading `_` stripped. The six rows in this slice match
//!   against the raw `name` the dispatch was handed, so the stored
//!   dispatch names keep that one leading underscore and both spellings
//!   must be listed literally: `NSGetExecutablePath` /
//!   `_NSGetExecutablePath`, `dyld_get_image_name` /
//!   `_dyld_get_image_name`, `dyld_get_image_header` /
//!   `_dyld_get_image_header`, `dyld_get_image_vmaddr_slide` /
//!   `_dyld_get_image_vmaddr_slide`, `dyld_image_count` /
//!   `_dyld_image_count`. Matching is exact `strcmp` equality against
//!   those literal spellings: no stripping is done here, so e.g.
//!   `__dyld_image_count` (two underscores) does not match and falls
//!   through, exactly as in C.
//! - Asymmetry preserved: `proc_pidpath` (`hostcall.c:1699`) has *only*
//!   the bare spelling in C. `_proc_pidpath` does not match and falls
//!   through to the generic host call even for our own pid. Stripping
//!   an underscore before matching would wrongly intercept it.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - `NSGetExecutablePath(buf, szp)` (`hostcall.c:1677-1680`):
//!   `need = g_guest_exec_path ? strlen(it)+1 : 0` (NUL included).
//!   Failure condition is `!buf || !szp || *szp < need` with C
//!   short-circuit order: `*szp` is read only when both pointers are
//!   non-null. On failure: `*szp = (uint32_t)need` iff `szp` non-null
//!   (the size-query protocol — also the path taken for a null `buf`
//!   with a valid `szp`, even when `need == 0`), no bytes are copied,
//!   return `(uint64_t)-1`. On success: copy `need` bytes including
//!   the NUL, `*szp = (uint32_t)need` (overwritten with the exact need,
//!   never left at a larger caller capacity; the cast truncates mod
//!   2^32 as in C), return 0. Note the null-path success case
//!   (`g_guest_exec_path == NULL`, non-null `buf`/`szp`, `*szp >= 0`):
//!   `need == 0`, C's `memcpy(buf, NULL, 0)` is inert, `*szp` becomes
//!   0 and the return is 0; Rust copies nothing for `need == 0` (same
//!   observable result, no null-source memcpy). No errno is written.
//! - `dyld_get_image_name(i)`: image 0 returns the
//!   `g_guest_exec_path` pointer itself (the `strdup` storage from
//!   `main.c:111`, handed to the guest as a host pointer) when set;
//!   every non-zero index, and index 0 with a null path, returns 0.
//! - `dyld_get_image_header(i)`: index 0 returns
//!   `g_guest_image_actual` (the main-image base snapshotted at
//!   `main.c:112`, 0 until then); non-zero returns 0.
//! - `dyld_get_image_vmaddr_slide(i)`: index 0 returns the main
//!   image's `g_slide` (restored to the main image's value after any
//!   dep load by the loader snapshot); non-zero returns 0.
//!   Together with the count below this answers only image 0 even
//!   though the count claims `1 + deps` images: a guest enumerating
//!   images `1..count` gets null name, null header and slide 0. That
//!   limitation is the C behaviour and is preserved.
//! - `dyld_image_count()`: `(uint64_t)(1 + g_dep_images_count)` — main
//!   image plus deps counted at `loader.c:442`. Runtime `dlopen`
//!   images are not counted (nothing else increments the counter).
//! - `proc_pidpath(pid, buf, bufsz)`: intercepted *only* when
//!   `(int)(int32_t)pid_x0 == getpid()` (the argument is truncated to
//!   32 bits first) *and* `g_guest_exec_path` is non-null; in every
//!   other case the C block does not return and the name falls through
//!   to the generic host tail. When intercepted: `need = strlen+1`;
//!   if `buf` non-null and `bufsz >= need`, copy including the NUL and
//!   return `need - 1` (length without NUL); otherwise return
//!   `(uint64_t)-1` and write nothing (no partial copy). No errno.
//! - Every intercepted row sets `x0` (or fails through, for
//!   `proc_pidpath`) and then `pc = strip_pac(x30)` and returns;
//!   `x30` is read after the `x0` write, as in C. No other registers
//!   or flags are touched by any row here.
//!
//! Integration TODOs:
//! - Call `try_execpath_dyld` / `try_execpath_dyld_current` from
//!   `host_call_dispatch` at the C position (`hostcall.c:1676`, after
//!   the `bn` dispatch block at `:1636-1675`, before `sysctlbyname`
//!   at `:1708`). `true` maps to C's `return` (pc already set to
//!   `strip_pac(x30)`); `false` maps to continuing the dispatch —
//!   required for unmatched names and for the `proc_pidpath`
//!   fallthrough cases above.
//! - Merge the locally defined `Cpu` / `CPU` and the `extern "C"` block
//!   with the shared definitions of slices 01/54/75/98/99; this file is
//!   intentionally self-contained until then.
//! - Globals stay C-owned for now (`hostcall.c:68-70`, `loader.c:9`).
//!   `ExecPathDyldState::snapshot` reads each once per dispatch; in C
//!   each row reads the globals it needs live, and the path pointer is
//!   read twice by the copy rows (`strlen` then `memcpy`). The writes
//!   happen only during startup/loading (`main.c:111-112`,
//!   `loader.c:442`, slide fixups in `map_guest`), before guest code
//!   runs, so a once-per-call snapshot is indistinguishable in
//!   practice; it does remove C's torn-read window if a future writer
//!   appears. When the storage moves to Rust, replace the extern
//!   statics with the shared definitions (no duplicates) and note the
//!   path pointer must stay stable and leaked: `dyld_get_image_name`
//!   returns it directly to the guest.
//! - The `buf` / `szp` arguments are guest addresses reinterpreted as
//!   host pointers under tl's identity mapping, exactly as C casts
//!   them (`hostcall.c:1677,1701`). C performs no `in_regions`
//!   validation before `*szp` reads/writes or the `memcpy`s (other
//!   than the null checks above); this port preserves that unchecked
//!   behaviour behind the functions' safety contracts. Hardening is a
//!   separate decision, not this slice.
//! - `strip_pac_impl` belongs to slice 54 (`memory.c:181`); the
//!   injectable `try_execpath_dyld_with` core takes it as a parameter
//!   so tests can run without the C registry, and the plain wrapper
//!   passes the real extern. `getpid` is declared directly (no libc
//!   crate) and is consulted only inside the `proc_pidpath` arm,
//!   matching C's lazy evaluation position.
//! - Not ported (absent in C, do not add here): per-image answers for
//!   deps (real names/headers/slides for indices > 0), counting
//!   runtime `dlopen` images, `_proc_pidpath` spelling, errno stores
//!   on the `-1` returns, and any validation of the guest buffers.

use std::cell::RefCell;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::ptr::{self, addr_of};

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// libc `getpid()` → `pid_t` (compared against the guest's `pid`
    /// argument truncated to 32 bits, `hostcall.c:1700`).
    fn getpid() -> c_int;
    /// `memory.c:181` — conditional PAC strip (slice 54); `tl.h:58`
    /// `strip_pac` forwards to it verbatim.
    fn strip_pac_impl(a: u64) -> u64;

    /// `hostcall.c:68` — `char *g_guest_exec_path` (`strdup` storage,
    /// set once at `main.c:111`, never freed or updated).
    static mut g_guest_exec_path: *mut c_char;
    /// `hostcall.c:69` — `uint64_t g_guest_image_actual` (main image
    /// base copied at `main.c:112`).
    static mut g_guest_image_actual: u64;
    /// `hostcall.c:70` — `int g_dep_images_count` (incremented at
    /// `loader.c:442`, never restored by loader snapshots).
    static mut g_dep_images_count: c_int;
    /// `loader.c:9` — `uint64_t g_slide` (main image slide after any
    /// dep load restores its snapshot).
    static mut g_slide: u64;
}

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (`V` renamed `v_overflow`, the C `v[32][2]` renamed `simd`).
/// A fresh value is all-zero, matching the zero-initialised C
/// thread-local. Only `x` and `pc` are touched by this slice.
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
// Dispatch-name classification (raw name; underscore quirk in the header)
// ---------------------------------------------------------------------------

/// Which of the six `hostcall.c:1676-1707` intercepts a dispatch name
/// selects. Matching is exact against the C `strcmp` spellings,
/// including the leading-underscore variants C lists — and excluding
/// `_proc_pidpath`, which C does not list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecPathDyldIntercept {
    /// `NSGetExecutablePath` / `_NSGetExecutablePath` (:1676).
    NsGetExecutablePath,
    /// `dyld_get_image_name` / `_dyld_get_image_name` (:1683).
    DyldGetImageName,
    /// `dyld_get_image_header` / `_dyld_get_image_header` (:1687).
    DyldGetImageHeader,
    /// `dyld_get_image_vmaddr_slide` / `_dyld_get_image_vmaddr_slide`
    /// (:1691).
    DyldGetImageVmaddrSlide,
    /// `dyld_image_count` / `_dyld_image_count` (:1695).
    DyldImageCount,
    /// `proc_pidpath` only — no underscore spelling in C (:1699).
    ProcPidpath,
}

/// Port of the six `strcmp` tests at `hostcall.c:1676-1699`, applied to
/// the raw dispatch `name` (a NUL-terminated string; comparison stops
/// at the first NUL, as `CStr::to_bytes` does). Nothing is stripped:
/// a one-underscore prefix matches only where C lists it, and the
/// `proc_pidpath` row matches only the bare spelling.
pub fn intercept_for_name(name: &CStr) -> Option<ExecPathDyldIntercept> {
    match name.to_bytes() {
        b"NSGetExecutablePath" | b"_NSGetExecutablePath" => {
            Some(ExecPathDyldIntercept::NsGetExecutablePath)
        }
        b"dyld_get_image_name" | b"_dyld_get_image_name" => {
            Some(ExecPathDyldIntercept::DyldGetImageName)
        }
        b"dyld_get_image_header" | b"_dyld_get_image_header" => {
            Some(ExecPathDyldIntercept::DyldGetImageHeader)
        }
        b"dyld_get_image_vmaddr_slide" | b"_dyld_get_image_vmaddr_slide" => {
            Some(ExecPathDyldIntercept::DyldGetImageVmaddrSlide)
        }
        b"dyld_image_count" | b"_dyld_image_count" => {
            Some(ExecPathDyldIntercept::DyldImageCount)
        }
        b"proc_pidpath" => Some(ExecPathDyldIntercept::ProcPidpath),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Snapshot of the C globals these rows read
// ---------------------------------------------------------------------------

/// The four globals the six rows read, copied out of C storage once
/// per dispatch (see TODOs for why the snapshot is indistinguishable
/// from C's live reads). `guest_exec_path` is the raw `strdup` pointer
/// from `main.c:111` — null until startup sets it, never freed — kept
/// as a pointer (not copied bytes) because `dyld_get_image_name`
/// returns that very pointer to the guest.
#[derive(Clone, Copy, Debug)]
pub struct ExecPathDyldState {
    pub guest_exec_path: *const c_char,
    pub guest_image_actual: u64,
    pub dep_images_count: c_int,
    pub slide: u64,
}

impl ExecPathDyldState {
    /// All-zero state: the pre-startup values of the C globals
    /// (`hostcall.c:68-70`, `loader.c:9`).
    pub const EMPTY: Self = Self {
        guest_exec_path: ptr::null(),
        guest_image_actual: 0,
        dep_images_count: 0,
        slide: 0,
    };

    /// Read the four C globals (`hostcall.c:68-70`, `loader.c:9`).
    pub fn snapshot() -> Self {
        // SAFETY: plain-value reads of the C globals, exactly as the
        // C rows read them; `addr_of!` avoids creating references to
        // the `static mut`s.
        unsafe {
            Self {
                guest_exec_path: addr_of!(g_guest_exec_path).read() as *const c_char,
                guest_image_actual: addr_of!(g_guest_image_actual).read(),
                dep_images_count: addr_of!(g_dep_images_count).read(),
                slide: addr_of!(g_slide).read(),
            }
        }
    }

    /// The guest executable path's bytes without the NUL: `None` iff
    /// the pointer is null, `Some(b"")` iff it points at an empty
    /// string (both cases occur in C's `strlen`/`memcpy` arithmetic).
    ///
    /// # Safety
    /// The pointer must be null or a valid NUL-terminated string that
    /// stays valid for the returned slice's lifetime — for the C-owned
    /// global this is the leaked `strdup` from `main.c:111`.
    pub fn exec_path_bytes(&self) -> Option<&[u8]> {
        if self.guest_exec_path.is_null() {
            None
        } else {
            // SAFETY: see the safety contract above; `CStr::to_bytes`
            // stops at the first NUL, as C's `strlen` does.
            Some(unsafe { CStr::from_ptr(self.guest_exec_path) }.to_bytes())
        }
    }
}

/// Current `g_guest_exec_path` pointer (may be null).
pub fn guest_exec_path_ptr() -> *const c_char {
    // SAFETY: plain-value read of the C global (`hostcall.c:68`).
    unsafe { addr_of!(g_guest_exec_path).read() as *const c_char }
}

/// Current `g_guest_exec_path` bytes: `None` iff the pointer is null.
/// See [`ExecPathDyldState::exec_path_bytes`] for the contract.
pub fn guest_exec_path_bytes() -> Option<&'static [u8]> {
    let p = guest_exec_path_ptr();
    if p.is_null() {
        None
    } else {
        // SAFETY: the C global is null or the leaked `strdup` from
        // `main.c:111`, which outlives every caller.
        Some(unsafe { CStr::from_ptr(p) }.to_bytes())
    }
}

/// Current `g_guest_image_actual` (`hostcall.c:69`).
pub fn guest_image_actual() -> u64 {
    // SAFETY: plain-value read of the C global.
    unsafe { addr_of!(g_guest_image_actual).read() }
}

/// Current `g_dep_images_count` (`hostcall.c:70`).
pub fn dep_images_count() -> c_int {
    // SAFETY: plain-value read of the C global.
    unsafe { addr_of!(g_dep_images_count).read() }
}

/// Current `g_slide` (`loader.c:9`).
pub fn slide() -> u64 {
    // SAFETY: plain-value read of the C global.
    unsafe { addr_of!(g_slide).read() }
}

// ---------------------------------------------------------------------------
// `NSGetExecutablePath` (hostcall.c:1676-1682)
// ---------------------------------------------------------------------------

/// `need = path ? strlen(path)+1 : 0`, NUL included (`:1678`).
pub fn ns_get_executable_path_need(exec_path: Option<&[u8]>) -> usize {
    exec_path.map_or(0, |p| p.len() + 1)
}

/// Copy `src` plus its terminating NUL to `dst` (`memcpy(buf, path,
/// need)` at `:1680`).
///
/// # Safety
/// `dst` must be valid for `src.len() + 1` writable bytes. Callers
/// establish this from the size check below, exactly where C relies on
/// the guest buffer being honestly sized.
fn copy_c_bytes(dst: *mut c_char, src: &[u8]) {
    // SAFETY: per this function's contract; the zero-length case writes
    // only the NUL, matching `memcpy(..., need)` with `need == 1` for
    // an empty path.
    unsafe {
        if !src.is_empty() {
            ptr::copy_nonoverlapping(src.as_ptr(), dst.cast::<u8>(), src.len());
        }
        ptr::write(dst.add(src.len()).cast::<u8>(), 0);
    }
}

/// Core of `NSGetExecutablePath` with the path's bytes supplied
/// directly (`hostcall.c:1677-1680`); returns the value C writes to
/// `x0`: 0 on success, `u64::MAX` (`(uint64_t)-1`) on failure.
///
/// The failure test keeps C's short-circuit order — `*szp` is read
/// only when both `buf` and `szp` are non-null — and on failure writes
/// `*szp = (uint32_t)need` iff `szp` is non-null (size query), copying
/// nothing. On success copies `need` bytes including the NUL and
/// stores `(uint32_t)need` (truncating, as the C cast does).
///
/// # Safety
/// `szp`, when non-null, must point to a valid writable `u32` (it is
/// written on every path where it is non-null, read only as above);
/// `buf`, when the success branch is taken, must be valid for `need`
/// writable bytes. These are C's unchecked assumptions at `:1677-1680`
/// (guest buffers under the identity mapping), preserved as-is.
pub fn ns_get_executable_path_with(
    buf: *mut c_char,
    szp: *mut u32,
    exec_path: Option<&[u8]>,
) -> u64 {
    let need = ns_get_executable_path_need(exec_path);

    // C: `if (!buf || !szp || *szp < need)` — `*szp` read last.
    let mut fail = buf.is_null() || szp.is_null();
    if !fail {
        // SAFETY: `szp` is non-null here (checked above, with the same
        // short-circuit order as C); per the contract it is readable.
        fail = (unsafe { *szp } as u64) < need as u64;
    }
    if fail {
        if !szp.is_null() {
            // SAFETY: per the contract `szp` is writable when non-null.
            unsafe { *szp = need as u32 };
        }
        return u64::MAX;
    }

    // Success: `buf`/`szp` non-null and `*szp >= need`. For a null
    // path `need == 0` and C's `memcpy(buf, NULL, 0)` copies nothing.
    if let Some(path) = exec_path {
        // SAFETY: `buf` is non-null and `*szp >= need == path.len()+1`
        // per the contract, so it holds `path.len()+1` writable bytes.
        copy_c_bytes(buf, path);
    }
    // SAFETY: `szp` is non-null and writable per the contract.
    unsafe { *szp = need as u32 };
    0
}

/// `NSGetExecutablePath` against the live C global
/// (`g_guest_exec_path`, `hostcall.c:68`).
pub fn ns_get_executable_path(buf: *mut c_char, szp: *mut u32) -> u64 {
    ns_get_executable_path_with(buf, szp, guest_exec_path_bytes())
}

// ---------------------------------------------------------------------------
// dyld image 0 queries (hostcall.c:1683-1698)
// ---------------------------------------------------------------------------

/// Core of `dyld_get_image_name(i)` (`:1684`): index 0 returns the
/// path pointer itself when set, everything else returns 0.
pub fn dyld_get_image_name_with(index: u64, exec_path: *const c_char) -> u64 {
    if index == 0 && !exec_path.is_null() {
        exec_path as usize as u64
    } else {
        0
    }
}

/// `dyld_get_image_name(i)` against the live `g_guest_exec_path`.
pub fn dyld_get_image_name(index: u64) -> u64 {
    dyld_get_image_name_with(index, guest_exec_path_ptr())
}

/// Core of `dyld_get_image_header(i)` (`:1688`): index 0 returns the
/// main image's actual base, everything else returns 0.
pub fn dyld_get_image_header_with(index: u64, guest_image_actual: u64) -> u64 {
    if index == 0 {
        guest_image_actual
    } else {
        0
    }
}

/// `dyld_get_image_header(i)` against the live `g_guest_image_actual`.
pub fn dyld_get_image_header(index: u64) -> u64 {
    dyld_get_image_header_with(index, guest_image_actual())
}

/// Core of `dyld_get_image_vmaddr_slide(i)` (`:1692`): index 0 returns
/// the main image's slide, everything else returns 0.
pub fn dyld_get_image_vmaddr_slide_with(index: u64, slide: u64) -> u64 {
    if index == 0 {
        slide
    } else {
        0
    }
}

/// `dyld_get_image_vmaddr_slide(i)` against the live `g_slide`.
pub fn dyld_get_image_vmaddr_slide(index: u64) -> u64 {
    dyld_get_image_vmaddr_slide_with(index, slide())
}

/// Core of `dyld_image_count()` (`:1696`):
/// `(uint64_t)(1 + g_dep_images_count)`. `wrapping_add` mirrors the
/// compiled two's-complement wrap; C signed overflow at `i32::MAX`
/// deps is unreachable (one increment per mapped dep image) and UB
/// there, so the deterministic wrap is the faithful choice.
pub fn dyld_image_count_with(dep_images_count: c_int) -> u64 {
    dep_images_count.wrapping_add(1) as u64
}

/// `dyld_image_count()` against the live `g_dep_images_count`.
pub fn dyld_image_count() -> u64 {
    dyld_image_count_with(dep_images_count())
}

// ---------------------------------------------------------------------------
// `proc_pidpath` own-process emulation (hostcall.c:1699-1707)
// ---------------------------------------------------------------------------

/// Core of the `proc_pidpath` intercept with every input explicit
/// (`:1700-1704`). Returns `None` for the C fallthrough cases — pid
/// argument (truncated to 32 bits, as `(int)(int32_t)x0`) not equal to
/// `own_pid`, or a null exec path — in which the C block writes
/// nothing and dispatch continues to the generic host call. Returns
/// `Some(ret)`: `Some(path_len)` after copying the path plus NUL when
/// `buf` is non-null and `bufsz >= path_len + 1`, else `Some(u64::MAX)`
/// (`(uint64_t)-1`) with nothing written.
///
/// The path pointer is dereferenced (for its length) only after both
/// fallthrough checks pass, matching C, which reaches `strlen` inside
/// the guarded block.
///
/// # Safety
/// `exec_path`, when non-null, must be a valid NUL-terminated string
/// (the leaked `strdup` of `main.c:111` for the C global); `buf`, when
/// the copy branch is taken, must hold `path_len + 1` writable bytes.
pub fn proc_pidpath_with(
    pid: u64,
    buf: *mut c_char,
    bufsz: u64,
    exec_path: *const c_char,
    own_pid: c_int,
) -> Option<u64> {
    // C: `(int)(int32_t)cpu.x[0] == getpid() && g_guest_exec_path`.
    if pid as u32 as c_int != own_pid || exec_path.is_null() {
        return None;
    }
    // SAFETY: per the contract above; `to_bytes` stops at the first
    // NUL, as C's `strlen` does.
    let path = unsafe { CStr::from_ptr(exec_path) }.to_bytes();
    let need = path.len() as u64 + 1;
    if !buf.is_null() && bufsz >= need {
        // SAFETY: `buf` is non-null with `bufsz >= need` writable
        // bytes per the contract.
        copy_c_bytes(buf, path);
        Some(need - 1)
    } else {
        Some(u64::MAX)
    }
}

/// `proc_pidpath` intercept against the live globals and the real
/// `getpid()` (`:1700-1704`); `None` is C's fallthrough.
pub fn proc_pidpath(pid: u64, buf: *mut c_char, bufsz: u64) -> Option<u64> {
    proc_pidpath_with(pid, buf, bufsz, guest_exec_path_ptr(), unsafe { getpid() })
}

// ---------------------------------------------------------------------------
// Dispatch entry (hostcall.c:1676-1707 inside host_call_dispatch)
// ---------------------------------------------------------------------------

/// Cores of the six intercepts against explicit dependencies, in
/// `host_call_dispatch` shape: `true` iff a row matched *and*
/// intercepted (C's `return` after `cpu.pc = strip_pac(cpu.x[30])`);
/// `false` means dispatch continues — unmatched name, or a
/// `proc_pidpath` fallthrough (own-pid/path check failed), in which
/// case `x0` and `pc` are left untouched, exactly as C falls through.
///
/// `own_pid` is consulted only in the `proc_pidpath` arm (C evaluates
/// `getpid()` there, before the exec-path null check inside
/// [`proc_pidpath_with`]); `strip_pac` is applied to `cpu.x[30]` after
/// the `x0` write, as at every C row.
pub fn try_execpath_dyld_with<F, G>(
    cpu: &mut Cpu,
    name: &CStr,
    state: &ExecPathDyldState,
    own_pid: F,
    strip_pac: G,
) -> bool
where
    F: FnOnce() -> c_int,
    G: FnOnce(u64) -> u64,
{
    let Some(intercept) = intercept_for_name(name) else {
        return false;
    };
    match intercept {
        ExecPathDyldIntercept::NsGetExecutablePath => {
            cpu.x[0] = ns_get_executable_path_with(
                cpu.x[0] as *mut c_char,
                cpu.x[1] as *mut u32,
                state.exec_path_bytes(),
            );
        }
        ExecPathDyldIntercept::DyldGetImageName => {
            cpu.x[0] = dyld_get_image_name_with(cpu.x[0], state.guest_exec_path);
        }
        ExecPathDyldIntercept::DyldGetImageHeader => {
            cpu.x[0] = dyld_get_image_header_with(cpu.x[0], state.guest_image_actual);
        }
        ExecPathDyldIntercept::DyldGetImageVmaddrSlide => {
            cpu.x[0] = dyld_get_image_vmaddr_slide_with(cpu.x[0], state.slide);
        }
        ExecPathDyldIntercept::DyldImageCount => {
            cpu.x[0] = dyld_image_count_with(state.dep_images_count);
        }
        ExecPathDyldIntercept::ProcPidpath => {
            let own = own_pid();
            match proc_pidpath_with(
                cpu.x[0],
                cpu.x[1] as *mut c_char,
                cpu.x[2],
                state.guest_exec_path,
                own,
            ) {
                Some(ret) => cpu.x[0] = ret,
                // Fallthrough: C leaves `x0`/`pc` alone and continues
                // the dispatch to the generic host call.
                None => return false,
            }
        }
    }
    cpu.pc = strip_pac(cpu.x[30]);
    true
}

/// The six intercepts against a caller-supplied state snapshot, with
/// the real `getpid()` and `strip_pac_impl` (`memory.c:181`, via the
/// `tl.h:58` wrapper's target). Drop-in body for the
/// `hostcall.c:1676-1707` rows: insert after the `bn` dispatch block
/// and before `sysctlbyname`; `true` means return from dispatch.
pub fn try_execpath_dyld(cpu: &mut Cpu, name: &CStr, state: &ExecPathDyldState) -> bool {
    try_execpath_dyld_with(
        cpu,
        name,
        state,
        || unsafe { getpid() },
        |a| unsafe { strip_pac_impl(a) },
    )
}

/// [`try_execpath_dyld`] over the raw `const char *name` the C dispatch
/// receives. A null name returns `false` instead of C's `strcmp(null)`
/// crash — unreachable in C dispatch, where `name` comes from the
/// import table.
///
/// # Safety
/// `name`, when non-null, must be a valid NUL-terminated string.
pub fn try_execpath_dyld_c_name(
    cpu: &mut Cpu,
    name: *const c_char,
    state: &ExecPathDyldState,
) -> bool {
    if name.is_null() {
        return false;
    }
    // SAFETY: per the contract above.
    let name = unsafe { CStr::from_ptr(name) };
    try_execpath_dyld(cpu, name, state)
}

/// [`try_execpath_dyld`] against this thread's mirrored `CPU` and a
/// fresh [`ExecPathDyldState::snapshot`] of the C globals.
pub fn try_execpath_dyld_current(name: &CStr) -> bool {
    let state = ExecPathDyldState::snapshot();
    CPU.with(|cpu| try_execpath_dyld(&mut cpu.borrow_mut(), name, &state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    fn name(s: &'static [u8]) -> &'static CStr {
        CStr::from_bytes_with_nul(s).expect("test names are NUL-terminated")
    }

    fn identity_strip(a: u64) -> u64 {
        a
    }

    fn state_for(path: *const c_char) -> ExecPathDyldState {
        ExecPathDyldState {
            guest_exec_path: path,
            guest_image_actual: 0x1_0000_0000,
            dep_images_count: 3,
            slide: 0x4000,
        }
    }

    // ---- underscore quirk / name matching -------------------------------

    #[test]
    fn both_spellings_match_for_the_five_dyld_rows() {
        for (bare, underscored, want) in [
            (
                &b"NSGetExecutablePath\0"[..],
                &b"_NSGetExecutablePath\0"[..],
                ExecPathDyldIntercept::NsGetExecutablePath,
            ),
            (
                &b"dyld_get_image_name\0"[..],
                &b"_dyld_get_image_name\0"[..],
                ExecPathDyldIntercept::DyldGetImageName,
            ),
            (
                &b"dyld_get_image_header\0"[..],
                &b"_dyld_get_image_header\0"[..],
                ExecPathDyldIntercept::DyldGetImageHeader,
            ),
            (
                &b"dyld_get_image_vmaddr_slide\0"[..],
                &b"_dyld_get_image_vmaddr_slide\0"[..],
                ExecPathDyldIntercept::DyldGetImageVmaddrSlide,
            ),
            (
                &b"dyld_image_count\0"[..],
                &b"_dyld_image_count\0"[..],
                ExecPathDyldIntercept::DyldImageCount,
            ),
        ] {
            assert_eq!(intercept_for_name(name(bare)), Some(want));
            assert_eq!(intercept_for_name(name(underscored)), Some(want));
        }
    }

    #[test]
    fn proc_pidpath_matches_bare_spelling_only() {
        assert_eq!(
            intercept_for_name(name(b"proc_pidpath\0")),
            Some(ExecPathDyldIntercept::ProcPidpath)
        );
        // The asymmetry in C (`hostcall.c:1699`): no underscore row.
        assert_eq!(intercept_for_name(name(b"_proc_pidpath\0")), None);
    }

    #[test]
    fn double_underscore_and_near_misses_do_not_match() {
        assert_eq!(intercept_for_name(name(b"__dyld_image_count\0")), None);
        assert_eq!(intercept_for_name(name(b"__NSGetExecutablePath\0")), None);
        assert_eq!(intercept_for_name(name(b"dyld_image_countx\0")), None);
        assert_eq!(intercept_for_name(name(b"printf\0")), None);
        assert_eq!(intercept_for_name(name(b"\0")), None);
    }

    // ---- NSGetExecutablePath --------------------------------------------

    #[test]
    fn ns_get_need_counts_the_nul_and_null_path_is_zero() {
        assert_eq!(ns_get_executable_path_need(Some(b"/tmp/guest")), 11);
        assert_eq!(ns_get_executable_path_need(Some(b"")), 1);
        assert_eq!(ns_get_executable_path_need(None), 0);
    }

    #[test]
    fn ns_get_size_query_via_null_buf_writes_need_and_fails() {
        let mut sz: u32 = 0;
        let r = ns_get_executable_path_with(
            ptr::null_mut(),
            &mut sz,
            Some(b"/usr/local/bin/guest"),
        );
        assert_eq!(r, u64::MAX);
        assert_eq!(sz, 22);
    }

    #[test]
    fn ns_get_too_small_copy_writes_no_bytes_and_reports_need() {
        let mut buf = [0xAAu8; 32];
        let mut sz: u32 = 5;
        let r = ns_get_executable_path_with(
            buf.as_mut_ptr().cast(),
            &mut sz,
            Some(b"/tmp/guest"),
        );
        assert_eq!(r, u64::MAX);
        assert_eq!(sz, 11);
        assert_eq!(buf, [0xAAu8; 32], "no partial copy on failure");
    }

    #[test]
    fn ns_get_exact_and_oversized_buffers_copy_nul_and_set_exact_need() {
        for cap in [11u32, 64] {
            let mut buf = [0xAAu8; 64];
            let mut sz: u32 = cap;
            let r = ns_get_executable_path_with(
                buf.as_mut_ptr().cast(),
                &mut sz,
                Some(b"/tmp/guest"),
            );
            assert_eq!(r, 0);
            assert_eq!(sz, 11, "need overwrites the caller capacity");
            assert_eq!(&buf[..11], b"/tmp/guest\0");
            assert_eq!(buf[11], 0xAA, "bytes past need are untouched");
        }
    }

    #[test]
    fn ns_get_null_szp_fails_without_touching_buf() {
        let mut buf = [0xAAu8; 16];
        let r = ns_get_executable_path_with(buf.as_mut_ptr().cast(), ptr::null_mut(), Some(b"/tmp/guest"));
        assert_eq!(r, u64::MAX);
        assert_eq!(buf, [0xAAu8; 16]);
    }

    #[test]
    fn ns_get_both_null_fails() {
        let r = ns_get_executable_path_with(ptr::null_mut(), ptr::null_mut(), Some(b"/tmp/guest"));
        assert_eq!(r, u64::MAX);
    }

    #[test]
    fn ns_get_null_path_need_zero_cases() {
        // buf + szp valid, *szp == 0 >= need(0): success, *szp := 0,
        // nothing copied (C's memcpy(..., 0) with a null source).
        let mut buf = [0xAAu8; 8];
        let mut sz: u32 = 0;
        let r = ns_get_executable_path_with(buf.as_mut_ptr().cast(), &mut sz, None);
        assert_eq!(r, 0);
        assert_eq!(sz, 0);
        assert_eq!(buf, [0xAAu8; 8]);

        // buf null still fails and still performs the size query,
        // even with need == 0.
        let mut sz: u32 = 77;
        let r = ns_get_executable_path_with(ptr::null_mut(), &mut sz, None);
        assert_eq!(r, u64::MAX);
        assert_eq!(sz, 0);
    }

    #[test]
    fn ns_get_empty_path_copies_just_the_nul() {
        let mut buf = [0xAAu8; 4];
        let mut sz: u32 = 1;
        let r = ns_get_executable_path_with(buf.as_mut_ptr().cast(), &mut sz, Some(b""));
        assert_eq!(r, 0);
        assert_eq!(sz, 1);
        assert_eq!(buf, [0, 0xAA, 0xAA, 0xAA]);
    }

    // ---- dyld image 0 queries -------------------------------------------

    #[test]
    fn dyld_get_image_name_only_image_zero_with_path() {
        let path = CString::new("/tmp/guest").unwrap();
        let p = path.as_ptr();
        assert_eq!(dyld_get_image_name_with(0, p), p as usize as u64);
        assert_eq!(dyld_get_image_name_with(1, p), 0);
        assert_eq!(dyld_get_image_name_with(u64::MAX, p), 0);
        assert_eq!(dyld_get_image_name_with(0, ptr::null()), 0);
        assert_eq!(dyld_get_image_name_with(5, ptr::null()), 0);
    }

    #[test]
    fn dyld_header_and_slide_only_image_zero() {
        assert_eq!(dyld_get_image_header_with(0, 0x1_0000_0000), 0x1_0000_0000);
        assert_eq!(dyld_get_image_header_with(0, 0), 0);
        assert_eq!(dyld_get_image_header_with(1, 0x1_0000_0000), 0);
        assert_eq!(dyld_get_image_vmaddr_slide_with(0, 0x4000), 0x4000);
        assert_eq!(dyld_get_image_vmaddr_slide_with(2, 0x4000), 0);
    }

    #[test]
    fn dyld_image_count_is_one_plus_deps() {
        assert_eq!(dyld_image_count_with(0), 1);
        assert_eq!(dyld_image_count_with(3), 4);
        assert_eq!(dyld_image_count_with(-1), 0);
        assert_eq!(dyld_image_count_with(-2), u64::MAX);
    }

    // ---- proc_pidpath -----------------------------------------------------

    #[test]
    fn proc_pidpath_own_pid_copies_and_returns_length_without_nul() {
        let path = CString::new("/tmp/guest").unwrap();
        let mut buf = [0xAAu8; 32];
        let r = proc_pidpath_with(4242, buf.as_mut_ptr().cast(), 32, path.as_ptr(), 4242);
        assert_eq!(r, Some(10));
        assert_eq!(&buf[..11], b"/tmp/guest\0");
        assert_eq!(buf[11], 0xAA);
    }

    #[test]
    fn proc_pidpath_pid_argument_is_truncated_to_32_bits() {
        let path = CString::new("/tmp/guest").unwrap();
        let mut buf = [0xAAu8; 32];
        // (int)(int32_t)x0: garbage in the top 32 bits is discarded.
        let pid_arg = 0xDEAD_BEEF_0000_0000u64 | 4242;
        let r = proc_pidpath_with(pid_arg, buf.as_mut_ptr().cast(), 32, path.as_ptr(), 4242);
        assert_eq!(r, Some(10));
    }

    #[test]
    fn proc_pidpath_exact_fit_and_one_short() {
        let path = CString::new("/tmp/guest").unwrap();
        let mut buf = [0xAAu8; 16];
        // need == 11: bufsz 11 fits exactly...
        let r = proc_pidpath_with(7, buf.as_mut_ptr().cast(), 11, path.as_ptr(), 7);
        assert_eq!(r, Some(10));
        // ...bufsz 10 (strlen, no room for the NUL) fails, writing nothing.
        let mut buf2 = [0xAAu8; 16];
        let r = proc_pidpath_with(7, buf2.as_mut_ptr().cast(), 10, path.as_ptr(), 7);
        assert_eq!(r, Some(u64::MAX));
        assert_eq!(buf2, [0xAAu8; 16]);
    }

    #[test]
    fn proc_pidpath_null_buf_fails() {
        let path = CString::new("/tmp/guest").unwrap();
        let r = proc_pidpath_with(7, ptr::null_mut(), 4096, path.as_ptr(), 7);
        assert_eq!(r, Some(u64::MAX));
    }

    #[test]
    fn proc_pidpath_other_pid_or_null_path_falls_through() {
        let path = CString::new("/tmp/guest").unwrap();
        let mut buf = [0xAAu8; 16];
        let r = proc_pidpath_with(8, buf.as_mut_ptr().cast(), 16, path.as_ptr(), 7);
        assert_eq!(r, None);
        assert_eq!(buf, [0xAAu8; 16], "fallthrough writes nothing");
        let r = proc_pidpath_with(7, buf.as_mut_ptr().cast(), 16, ptr::null(), 7);
        assert_eq!(r, None);
        assert_eq!(buf, [0xAAu8; 16]);
    }

    #[test]
    fn proc_pidpath_empty_path_returns_zero_and_writes_nul() {
        let path = CString::new("").unwrap();
        let mut buf = [0xAAu8; 4];
        let r = proc_pidpath_with(7, buf.as_mut_ptr().cast(), 1, path.as_ptr(), 7);
        assert_eq!(r, Some(0));
        assert_eq!(buf, [0, 0xAA, 0xAA, 0xAA]);
    }

    // ---- dispatch ---------------------------------------------------------

    #[test]
    fn dispatch_ns_get_both_spellings_set_x0_and_pc() {
        let path = CString::new("/tmp/guest").unwrap();
        let state = state_for(path.as_ptr());
        for n in [&b"NSGetExecutablePath\0"[..], &b"_NSGetExecutablePath\0"[..]] {
            let mut mm = vec![0xAAu8; 64];
            let mut sz: u32 = 64;
            let mut cpu = Cpu::new();
            cpu.x[0] = mm.as_mut_ptr() as u64;
            cpu.x[1] = &mut sz as *mut u32 as u64;
            cpu.x[30] = 0xABCD_0000_1000;
            let handled = try_execpath_dyld_with(&mut cpu, name(n), &state, || 7, |a| a & 0x0000_FFFF_FFFF_FFFF);
            assert!(handled);
            assert_eq!(cpu.x[0], 0);
            assert_eq!(cpu.pc, 0x1000, "pc = strip_pac(x30) via the injected strip");
            assert_eq!(&mm[..11], b"/tmp/guest\0");
            assert_eq!(sz, 11);
        }
    }

    #[test]
    fn dispatch_dyld_rows_answer_image_zero_only() {
        let path = CString::new("/tmp/guest").unwrap();
        let state = state_for(path.as_ptr());

        let mut cpu = Cpu::new();
        cpu.x[30] = 0x2000;
        assert!(try_execpath_dyld_with(&mut cpu, name(b"_dyld_get_image_name\0"), &state, || 7, identity_strip));
        assert_eq!(cpu.x[0], path.as_ptr() as usize as u64);
        assert_eq!(cpu.pc, 0x2000);

        let mut cpu = Cpu::new();
        cpu.x[0] = 1;
        cpu.x[30] = 0x2000;
        assert!(try_execpath_dyld_with(&mut cpu, name(b"dyld_get_image_name\0"), &state, || 7, identity_strip));
        assert_eq!(cpu.x[0], 0);

        let mut cpu = Cpu::new();
        cpu.x[30] = 0x2000;
        assert!(try_execpath_dyld_with(&mut cpu, name(b"dyld_get_image_header\0"), &state, || 7, identity_strip));
        assert_eq!(cpu.x[0], 0x1_0000_0000);

        let mut cpu = Cpu::new();
        cpu.x[30] = 0x2000;
        assert!(try_execpath_dyld_with(&mut cpu, name(b"_dyld_get_image_vmaddr_slide\0"), &state, || 7, identity_strip));
        assert_eq!(cpu.x[0], 0x4000);

        let mut cpu = Cpu::new();
        cpu.x[30] = 0x2000;
        assert!(try_execpath_dyld_with(&mut cpu, name(b"dyld_image_count\0"), &state, || 7, identity_strip));
        assert_eq!(cpu.x[0], 4, "1 + 3 deps");
    }

    #[test]
    fn dispatch_proc_pidpath_intercepts_own_pid_only() {
        let path = CString::new("/tmp/guest").unwrap();
        let state = state_for(path.as_ptr());

        // Own pid: intercepted, x0 = length, pc advanced.
        let mut buf = [0xAAu8; 32];
        let mut cpu = Cpu::new();
        cpu.x[0] = 4242;
        cpu.x[1] = buf.as_mut_ptr() as u64;
        cpu.x[2] = 32;
        cpu.x[30] = 0x2000;
        assert!(try_execpath_dyld_with(&mut cpu, name(b"proc_pidpath\0"), &state, || 4242, identity_strip));
        assert_eq!(cpu.x[0], 10);
        assert_eq!(cpu.pc, 0x2000);
        assert_eq!(&buf[..11], b"/tmp/guest\0");

        // Other pid: fallthrough leaves x0/pc untouched, writes nothing.
        let mut buf = [0xAAu8; 32];
        let mut cpu = Cpu::new();
        cpu.x[0] = 9999;
        cpu.x[1] = buf.as_mut_ptr() as u64;
        cpu.x[2] = 32;
        cpu.x[30] = 0x2000;
        cpu.pc = 0x1111;
        assert!(!try_execpath_dyld_with(&mut cpu, name(b"proc_pidpath\0"), &state, || 4242, identity_strip));
        assert_eq!(cpu.x[0], 9999);
        assert_eq!(cpu.pc, 0x1111);
        assert_eq!(buf, [0xAAu8; 32]);

        // The underscore spelling is not a row at all in C.
        assert!(!try_execpath_dyld_with(&mut cpu, name(b"_proc_pidpath\0"), &state, || 4242, identity_strip));
        assert_eq!(cpu.x[0], 9999);
    }

    #[test]
    fn dispatch_unmatched_name_leaves_cpu_untouched() {
        let path = CString::new("/tmp/guest").unwrap();
        let state = state_for(path.as_ptr());
        let mut cpu = Cpu::new();
        cpu.x[0] = 0xDEAD;
        cpu.x[30] = 0x2000;
        cpu.pc = 0x1111;
        assert!(!try_execpath_dyld_with(&mut cpu, name(b"printf\0"), &state, || 7, |a| a));
        assert_eq!(cpu.x[0], 0xDEAD);
        assert_eq!(cpu.pc, 0x1111);
    }

    #[test]
    fn state_exec_path_bytes_distinguishes_null_and_empty() {
        let empty = ExecPathDyldState::EMPTY;
        assert_eq!(empty.exec_path_bytes(), None);
        let path = CString::new("").unwrap();
        let state = state_for(path.as_ptr());
        assert_eq!(state.exec_path_bytes(), Some(&b""[..]));
        let path = CString::new("/tmp/guest").unwrap();
        let state = state_for(path.as_ptr());
        assert_eq!(state.exec_path_bytes(), Some(&b"/tmp/guest"[..]));
    }
}
