//! Slice 72 — guest `dlopen` / `dlsym` / `dlclose` / `dlerror`:
//! the per-image registry, arm64 Mach-O probing, guest-path
//! resolution, and the four `host_call_dispatch` intercepts.
//!
//! C sources ported:
//! - `src/hostcall.c:1476` — `DlImg { realpath, handle, syms, nsyms,
//!   refcount, next }`.
//! - `src/hostcall.c:1477-1479` — `g_dl_images` list head,
//!   `g_dl_lock` (`PTHREAD_MUTEX_INITIALIZER`), and the
//!   `_Thread_local char g_dl_error[512]` buffer.
//! - `src/hostcall.c:1480-1482` — `dl_is_system_path`.
//! - `src/hostcall.c:1483-1501` — `dl_probe_arm64`: thin and fat
//!   Mach-O arm64 detection.
//! - `src/hostcall.c:1502-1514` — `dl_search_rec`: bounded recursive
//!   basename search (internal to `dl_resolve_guest_path`).
//! - `src/hostcall.c:1515-1543` — `dl_resolve_guest_path`: candidate
//!   generation for absolute paths, `@rpath/` / `@executable_path/` /
//!   `@loader_path/` install names, plain relative names, the
//!   unconditional basename tries, and the recursive-search fallback.
//! - `src/hostcall.c:1544-1550` — `dl_find_handle`.
//! - `src/hostcall.c:1551-1559` — `dl_lookup_in_image` (exact, then
//!   `_`-prefixed fallback).
//! - `src/hostcall.c:1560-1564` — `dl_read_guest_str` (byte-at-a-time
//!   guest-string copy through `rd_mem`).
//! - `src/hostcall.c:2022-2058` — the `dlopen` intercept: SDL host
//!   shortcut, guest-path resolution, realpath-keyed dedup/refcount,
//!   unlocked `guest_load_image_at_runtime`, capture steal, publish.
//! - `src/hostcall.c:2059-2063` — the `dlclose` intercept.
//! - `src/hostcall.c:2064-2068` — the `dlerror` intercept.
//! - `src/hostcall.c:2069-2086` — the `dlsym` intercept: guest-image
//!   handle, main-image handle, else `resolve_symbol`.
//! - Declarations/storage referenced (not ported here): `src/tl.h:54`
//!   (`rd_mem`), `:56-58` (`strip_pac` → `strip_pac_impl`), `:61`
//!   (`Cpu`), `:73` (`GuestSym`), `:78` (`guest_sym_lookup`), `:80`
//!   (`resolve_symbol`), `:96` (`g_guest_image_actual`), `:122`
//!   (`guest_load_image_at_runtime`), `:124-126` (`g_dl_capture{,_n,
//!   _cap,_on}`, `g_guest_exec_path`); storage at
//!   `src/hostcall.c:41` (capture globals) and `:68-69` (exec path,
//!   main image actual). `RTLD_NOW`/`RTLD_GLOBAL` are `0x2`/`0x8` in
//!   the macOS SDK `<dlfcn.h>`; `F_OK` is `0` in `<unistd.h>`.
//!
//! Representation (idiomatic Rust, semantics kept): the C linked
//! list + `pthread_mutex_t` become `DL_IMAGES:
//! OnceLock<Mutex<Vec<Arc<DlImg>>>>` — the design already chosen in
//! slice 98 (`98-globals.rs:1228-1262`, dedup TODO below). The C
//! `next` field is dropped: list order is Vec order, and all scans
//! run newest-first (`iter().rev()`) to reproduce C's prepend-at-head
//! order. `refcount` is an `AtomicU32` (C `int`, incremented under
//! the lock on the dedup path, decremented at `dlclose`); `syms` /
//! `nsyms` stay the stolen raw capture pointer for now (see TODO 2).
//! `DL_ERROR` is a `thread_local!` fixed `[u8; 512]` (slice 98's
//! `DL_ERROR`), because the `dlerror` intercept hands its address to
//! the guest. Handlers take `&mut Cpu` (local mirror, slice 73's
//! pattern) plus the `try_dl_intercept_current` wrapper over a
//! thread-local `CPU`.
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - Lock discipline: one registry lock, held only for scans,
//!   refcount increments on the dedup path, and the publish insert —
//!   never across `guest_load_image_at_runtime`, the host `dlopen`
//!   (SDL shortcut), `realpath`/`access`/probing/search, or
//!   `resolve_symbol`/`guest_sym_lookup`. In particular the dedup
//!   check unlocks *before* the guest load and does not recheck
//!   after it, so two concurrent `dlopen`s of the same path can both
//!   miss, both load, and both publish; the newest then wins every
//!   later handle scan. Preserved exactly.
//! - `dlclose` leak semantics: a found image's refcount is
//!   decremented (floor 0) and 0 is returned, but the `DlImg`, its
//!   symbols, and the guest mapping are never removed or freed.
//!   Reaching 0 does not unregister anything: `dlsym` on the handle
//!   still works afterwards, and a later `dlopen` of the same path
//!   finds the same entry and bumps the refcount back up instead of
//!   reloading. (Here the `Arc` in the registry is simply never
//!   removed, which is the same leak, made type-safe.)
//! - `dlerror` buffer: thread-local, 512 bytes, `snprintf`-truncated
//!   writes. Only the guest-load failure (`dlopen(%s): tl
//!   guest-load failed`) and the guest-image `dlsym` miss (`dlsym(%s):
//!   symbol not found in guest image`) set it in this slice. A
//!   successful `dlopen`/`dlsym` does not clear a stale error; the
//!   main-handle `dlsym` miss does not set one; the SDL shortcut
//!   returning a null host handle does not set one. The intercept
//!   returns the buffer address and clears only byte 0 (bytes past
//!   the new NUL keep stale contents, invisible to C-string readers),
//!   or 0 when byte 0 is already 0. Fallthrough guest loads (null /
//!   empty / system / unresolved path) set nothing here — the
//!   generic host `dlopen` tail owns that case.
//! - Fallthrough contract: `handle_dlopen` returns `false` (caller
//!   runs the generic host `dlopen` with `x0`/`x1` untouched) when
//!   `x0 == 0`, when the path resolves to no arm64 candidate, and
//!   for system paths / empty strings (via `dl_resolve_guest_path`
//!   returning `None`). `handle_dlclose` returns `false` for
//!   non-guest handles (generic host `dlclose`). `handle_dlerror`
//!   and `handle_dlsym` always intercept. Name matching is the
//!   exact bare spellings `dlopen`/`dlclose`/`dlerror`/`dlsym` only
//!   — no leading-underscore variants, as in C at `:2022,2059,2064,
//!   2069` (the dispatch name has the Mach-O `_` already stripped by
//!   the import table, `hostcall.c:73`).
//! - SDL shortcut (`:2025-2029`): any guest path containing the
//!   substring `libSDL` goes to the host, before resolution —
//!   `libSDL3` anywhere in the string selects
//!   `/usr/local/lib/libSDL3.dylib`, otherwise
//!   `/usr/local/lib/libSDL2-2.0.0.dylib`, opened
//!   `RTLD_NOW|RTLD_GLOBAL`. A failed host open is still handled
//!   (`x0 = 0`, pc set), with no `dlerror` set.
//! - `dlsym` routing (`:2071-2085`): guest-image `Arc` first (miss
//!   sets the error, returns 0); then the main handle
//!   `g_guest_image_actual | 1` — with the quirk that when
//!   `g_guest_image_actual == 0` the main handle is 0, so
//!   `dlsym(RTLD_DEFAULT, …)` (handle 0) takes the main path, not
//!   `resolve_symbol`. Main-path lookup is `guest_sym_lookup(name)`,
//!   then `guest_sym_lookup("_" + name)` (1056-byte `ub` buffer in
//!   C) when the name does not start with `_`; a miss there sets no
//!   error. Everything else (host handles, `RTLD_NEXT`, garbage
//!   handles) goes to `resolve_symbol(name)`.
//! - `dl_lookup_in_image`: exact `strcmp` over the captured symbols,
//!   then, only if the name does not start with `_`, a second pass
//!   for `"_" + name` truncated to 511 chars (C `ubuf[512]` — at most
//!   510 name bytes survive). The intercept's main-path fallback
//!   uses `ub[1056]` instead (1054 name bytes); both truncations are
//!   preserved at their own sites.
//! - Guest strings are bytes, not UTF-8: `dl_read_guest_str` copies
//!   through `rd_mem(addr+i, 1)` until NUL or `bufsz-1` bytes, then
//!   forces `buf[bufsz-1] = 0` (a string with no NUL in range loses
//!   its last copied byte to that forced NUL). Intercepts read into
//!   1024-byte buffers. Non-UTF-8 bytes flow through `CStr`/`CString`
//!   byte APIs; `to_string_lossy()` is used only for trace output.
//! - `dl_probe_arm64` quirks: the thin case compares the *native-
//!   endian* `cputype` word (C `fread(&ct, …)` on the little-endian
//!   host; `from_ne_bytes` here). The fat case reads the count as
//!   big-endian and then strides 8 bytes per iteration — not the
//!   20-byte `fat_arch` stride (`hostcall.c:1493`) — comparing only
//!   the first word of each 8-byte pair, for `min(nfat_arch, 16)`
//!   iterations. The words actually compared are therefore arch-
//!   stream words 0, 2, 4, …: arch 0's cputype (word 0) is checked,
//!   but arch 1's cputype (word 5) falls in a second word and is
//!   *never* compared — a typical two-arch fat file with arm64
//!   second probes false here and falls through to the generic host
//!   `dlopen` — while arch 2's cputype (word 10) is reached only
//!   when `nfat_arch > 5`. Checked non-cputype words (arch 0's
//!   offset/align, arch 1's subtype/size, …) equal to `0x0100000C`
//!   false-positive. All preserved. Short reads end the probe as
//!   failure (thin) or break the loop (fat), as C's `fread` counts.
//! - `dl_resolve_guest_path` candidate order and truncation: every
//!   candidate is built in a 4096-byte `snprintf` buffer (truncated
//!   to 4095 bytes + NUL) and tried with `access(F_OK)` then the
//!   arm64 probe. Order: absolute path as-is; `@rpath/` →
 //!   `<execdir>/../Frameworks/<rest>`, `<execdir>/<rest>`;
//!   `@executable_path/` → `<execdir>/<rest>`; `@loader_path/` →
//!   `<execdir>/<rest>`; any non-absolute path (which includes the
//!   `@…` forms, on top of their specific tries) →
//!   `<execdir>/<path>`, `./<path>`; then unconditionally
//!   `<execdir>/../Frameworks/<base>`, `<execdir>/<base>` where
//!   `<base>` is the substring after the last `/`. Finally a
//!   recursive search for `<base>` under `<execdir>/../..` at depth
//!   4 (see `dl_search_rec`), probed before use. `execdir` is
//!   derived by truncating the exec path to 4095 bytes and cutting
//!   at the last `/` (`*s = 0`): no slash leaves the whole string
//!   (`"prog"` → `"prog"`, null → `"."`), a leading slash yields the
//!   empty string (candidates then start with `/`). Preserved
//!   byte-for-byte; `Path::parent` would differ.
//! - `dl_search_rec`: `stat` semantics (symlinks followed —
//!   `fs::metadata` here), regular-file name match stops the scan,
//!   directories (including one named exactly `<base>`) are descended
//!   at `depth-1`, depth `< 0` stops before opening, unreadable
//!   directories and un-stat-able entries are skipped silently.
//!   Entry order is OS `readdir` order in both languages (Rust's
//!   `read_dir` never yields `.`/`..`; C skips them explicitly —
//!   the check is kept, inert). Each joined path is formed in a
//!   4096-byte buffer, truncating as C's `snprintf(pth, …)` does.
//! - Dedup key: `realpath(candidate)` when it succeeds (4096-byte
//!   buffer), else the candidate verbatim — checked under the lock
//!   against each image's stored key before loading; the stored key
//!   is a copy made at publish time. Handle is `actual | 1`.
//! - Capture steal (`:2045-2048`): on a successful load the image
//!   takes `g_dl_capture` / `g_dl_capture_n`, and the globals are
//!   reset to null/0/0 (`g_dl_capture_cap` included;
//!   `g_dl_capture_on` is the loader's, cleared by slice 49's path).
//!   On load failure the capture globals are *not* touched (the
//!   buffer is left for the next load's reset to leak, as in C).
//!   On a dedup hit no load happens and the capture is untouched.
//! - Traces use `eprintln!` in place of `fprintf(stderr, …)` with
//!   the same text (`%#llx` via `c_hex`: `0` prints as `0`, else
//!   `0x…`; `%p` via `{:p}`), each site re-testing `TL_TRACE_DL`
//!   presence (`var_os().is_some()` — set-but-empty traces, matching
//!   `getenv(...) != NULL`).
//!
//! Integration TODOs:
//! 1. Storage cutover: `DL_IMAGES` / `DL_ERROR` / `CPU` / `Cpu` /
//!    `GuestSym` are defined locally here; slice 98
//!    (`98-globals.rs`) defines `DL_IMAGES`, `DL_ERROR`, and its own
//!    `DlImg`/`GuestSym`, and slices 01/54/73/75/95/99 define `Cpu`.
//!    At integration keep exactly one definition of each (the
//!    slice-98/99 shared ones), delete the locals, and do not run
//!    the C list and the Rust registry side by side — `dlsym` would
//!    split-brain across two registries. The extern globals that
//!    remain C-owned until then are declared in the block below.
//! 2. Capture bridge: `DlImg.syms`/`nsyms` here are the raw stolen
//!    `g_dl_capture` pointer/count (C layout `GuestSym` defined
//!    locally). When the guest-symbol registry moves to Rust
//!    (slice 98 `GuestSymRegistry`, whose `capture` Vec is
//!    `mem::take`n by this handler), switch `syms` to an owned
//!    `Vec<GuestSym>` of owned names and delete the raw steal. The
//!    raw form is sound only under the C invariants kept here: the
//!    capture buffer is never realloc'd, freed, or appended to
//!    after the steal (the loader clears `g_dl_capture_on` before
//!    `guest_load_image_at_runtime` returns), and `nsyms` entries
//!    are valid. Defensive divergences exist only where C would
//!    crash: a null image/syms or `nsyms <= 0` returns 0 (C
//!    dereferences), and a null symbol name is skipped (C `strcmp`
//!    on null crashes on reaching it).
//! 3. `Cpu` threading: C handlers read/write the `_Thread_local cpu`
//!    (`interp.c:4`); here they take `&mut Cpu` and
//!    `try_dl_intercept_current` borrows the thread-local `CPU`
//!    mirror. Thread the real interpreter `Cpu` through (or sync
//!    the mirror around dispatch) when slices merge, as in slice 01
//!    TODO 3. `strip_pac` is the extern `strip_pac_impl` (slice 54).
//! 4. Call site: invoke `try_dl_intercept` at the C position in
//!    `host_call_dispatch` (`hostcall.c:2022`, after the
//!    `objc_getClass` row and before the `math_fp_nargs` row);
//!    `true` maps to C's `return` (pc already set), `false` to
//!    continuing dispatch — for `dlopen`/`dlclose` that means the
//!    generic host-call tail with the original arguments intact.
//! 5. `dlclose` mechanism deviation (same observable counts): C
//!    finds under `g_dl_lock`, drops it, and re-locks to decrement.
//!    Here the `Arc` clone outlives the lock and the decrement is a
//!    `fetch_update` CAS loop on the atomic refcount, which
//!    serializes exactly like the C lock (total decrements =
//!    min(closes, refs), floor 0). The dedup increment stays under
//!    the registry lock, as in C. Refcount overflow wraps (u32
//!    atomic) where C's signed `int` overflow is UB — unreachable
//!    in practice (2^31 dlopens of one path).
//! 6. Allocation: `Arc::new(DlImg)` + owned `Vec<u8>` key replace
//!    C's `calloc`/`strdup`, and the candidate `CString` is dropped
//!    where C `free(hp)`s — allocation failure aborts (Rust) where
//!    C dereferences the null `calloc` result. Neither is reachable
//!    within the loader invariants; the registry entries leak for
//!    process life either way (by design, see `dlclose` above).
//! 7. Poison policy: registry locking recovers the inner data on
//!    poison (`into_inner`), mirroring slice 98 — a C
//!    `pthread_mutex_t` has no poison concept and C keeps running.
//!    No guest code, host `dlopen`, or allocation that can panic
//!    runs under the lock in this slice (the `push` in insert can
//!    abort on OOM, which is process-fatal regardless).
//! 8. Not ported / absent in C (do not add here): `_dlopen` /
//!    `_dlsym` / `_dlclose` / `_dlerror` spellings, `dladdr`,
//!    `RTLD_NEXT` search-order semantics (falls to
//!    `resolve_symbol`, as C), unloading on refcount 0, counting
//!    runtime images in `dyld_image_count` (slice 73), and any
//!    validation of guest string pointers beyond `rd_mem`.

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{self, addr_of, addr_of_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

// ---------------------------------------------------------------------------
// Constants (buffer sizes and flags from the C sites)
// ---------------------------------------------------------------------------

/// `char cand[4096]` / `rp[4096]` / `pth[4096]` / `root[4096]` /
/// `found[4096]` / `execdir[4096]` (`hostcall.c:1520-1540,2033`).
pub const DL_PATH_BUF: usize = 4096;
/// Guest-string buffers in the intercepts (`gpath[1024]`, `buf[1024]`,
/// `hostcall.c:2024,2070`).
pub const DL_GUEST_STR_BUF: usize = 1024;
/// `g_dl_error[512]` (`hostcall.c:1479`); also `ubuf[512]` in
/// `dl_lookup_in_image` (`:1552`).
pub const DL_ERROR_SIZE: usize = 512;
/// `ub[1056]` in the main-handle `dlsym` fallback (`hostcall.c:2081`).
pub const DL_DLSYM_UBUF_SIZE: usize = 1056;
/// `CPU_TYPE_ARM64` (`<mach-o/loader.h>`), compared at `:1488,1495`.
pub const CPU_TYPE_ARM64: u32 = 0x0100_000C;
/// Thin Mach-O 64-bit magic bytes, little-endian (`:1487`).
pub const MACH_MAGIC_64_BYTES: [u8; 4] = [0xCF, 0xFA, 0xED, 0xFE];
/// Fat Mach-O magic bytes (`:1489`).
pub const FAT_MAGIC_BYTES: [u8; 4] = [0xCA, 0xFE, 0xBA, 0xBE];
/// `RTLD_NOW` (SDK `<dlfcn.h>`).
pub const RTLD_NOW: c_int = 0x2;
/// `RTLD_GLOBAL` (SDK `<dlfcn.h>`).
pub const RTLD_GLOBAL: c_int = 0x8;
/// `F_OK` (`<unistd.h>`), the `access` mode in `DL_TRY` (`:1524`).
pub const F_OK: c_int = 0;
/// Recursion depth passed to `dl_search_rec` (`:1541`).
pub const DL_SEARCH_DEPTH: c_int = 4;
/// Fat-arch iteration cap (`i < 16`, `:1492`).
pub const DL_FAT_MAX_ARCHES: u32 = 16;

// ---------------------------------------------------------------------------
// Guest symbol (capture-element layout) and the per-image registry
// ---------------------------------------------------------------------------

/// `GuestSym { char *name; uint64_t addr; }` (`tl.h:73`), layout-
/// compatible. This is the element type of the stolen C capture
/// buffer `g_dl_capture`; see TODO 2 for the owned replacement.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GuestSym {
    pub name: *mut c_char,
    pub addr: u64,
}

#[cfg(target_pointer_width = "64")]
const _: [(); 16] = [(); std::mem::size_of::<GuestSym>()];

/// One registered guest image (`hostcall.c:1476`), minus the C
/// `next` linkage (Vec order here; scans are newest-first). All
/// fields are immutable after publish except `refcount`.
#[derive(Debug)]
pub struct DlImg {
    /// Dedup key bytes (`realpath` of the candidate when it
    /// succeeded, else the candidate verbatim), no NUL.
    pub realpath: Vec<u8>,
    /// `guest_load_image_at_runtime` result `| 1` (`:2046`).
    pub handle: u64,
    /// Stolen capture array (`g_dl_capture` at publish, `:2047`);
    /// never freed or mutated afterwards (see TODO 2).
    pub syms: *mut GuestSym,
    /// Number of valid entries in `syms` (`g_dl_capture_n`).
    pub nsyms: c_int,
    /// Opens (+1 per repeat `dlopen`) minus closes (floor 0).
    pub refcount: AtomicU32,
}
unsafe impl Send for DlImg {}
unsafe impl Sync for DlImg {}

impl DlImg {
    /// New image with refcount 1 (`:2046`: `im->refcount = 1`).
    pub fn new(realpath: Vec<u8>, handle: u64, syms: *mut GuestSym, nsyms: c_int) -> Self {
        Self {
            realpath,
            handle,
            syms,
            nsyms,
            refcount: AtomicU32::new(1),
        }
    }

    /// Dedup-hit increment (`:2037`, under the registry lock there).
    pub fn inc_ref(&self) {
        self.refcount.fetch_add(1, Ordering::Relaxed);
    }

    /// `dlclose` decrement (`:2061`): only while > 0. The CAS loop
    /// (`fetch_update`) makes concurrent closes serialize exactly
    /// like C's lock-protected check-then-decrement.
    pub fn dec_ref(&self) {
        let _ = self.refcount.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            if v > 0 {
                Some(v - 1)
            } else {
                None
            }
        });
    }

    pub fn refs(&self) -> u32 {
        self.refcount.load(Ordering::Relaxed)
    }
}

/// `g_dl_images` + `g_dl_lock` (`hostcall.c:1477-1478`), Rust-owned
/// (see the header's representation note and TODO 1).
pub static DL_IMAGES: OnceLock<Mutex<Vec<Arc<DlImg>>>> = OnceLock::new();

pub fn dl_images() -> &'static Mutex<Vec<Arc<DlImg>>> {
    DL_IMAGES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Lock the registry, recovering from poison (TODO 7).
fn dl_lock() -> MutexGuard<'static, Vec<Arc<DlImg>>> {
    dl_images()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

// ---------------------------------------------------------------------------
// CPU state (local mirror; see TODO 3)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (`V` renamed `v_overflow`, the C `v[32][2]` renamed `simd`).
/// Only `x` and `pc` are touched by this slice.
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
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    // Globals owned by hostcall.c / loader.c until integration.
    /// Capture buffer stolen at publish (`hostcall.c:41`, `tl.h:124`).
    static mut g_dl_capture: *mut GuestSym;
    static mut g_dl_capture_n: c_int;
    static mut g_dl_capture_cap: c_int;
    /// Main executable path (`hostcall.c:68`, `tl.h:126`), may be null.
    static mut g_guest_exec_path: *mut c_char;
    /// Main image base (`hostcall.c:69`, `tl.h:96`).
    static mut g_guest_image_actual: u64;

    /// `rd_mem` (`tl.h:54`): guest-memory read, used byte-wise.
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `strip_pac_impl` (`tl.h:58` wrapper target; slice 54).
    fn strip_pac_impl(a: u64) -> u64;
    /// `guest_sym_lookup` (`tl.h:78`): global guest-symbol table.
    fn guest_sym_lookup(name: *const c_char) -> u64;
    /// `resolve_symbol` (`tl.h:80`): host/import resolution fallback.
    fn resolve_symbol(sym: *const c_char) -> *mut c_void;
    /// `guest_load_image_at_runtime` (`tl.h:122`; slice 49).
    fn guest_load_image_at_runtime(path: *const c_char) -> u64;

    /// Host `<dlfcn.h>` `dlopen` (SDL shortcut only).
    fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
    /// Host `realpath` into a caller buffer (dedup key).
    fn realpath(path: *const c_char, resolved: *mut c_char) -> *mut c_char;
    /// Host `access` (`F_OK` existence test in candidate tries).
    fn access(path: *const c_char, mode: c_int) -> c_int;
}

// ---------------------------------------------------------------------------
// dlerror buffer (hostcall.c:1479, 2064-2068)
// ---------------------------------------------------------------------------

thread_local! {
    /// `g_dl_error[512]`: the TLS storage itself is the buffer whose
    /// address is handed to the guest, so it must be a fixed
    /// thread-local array, not a per-call allocation.
    pub static DL_ERROR: RefCell<[u8; DL_ERROR_SIZE]> = RefCell::new([0; DL_ERROR_SIZE]);
}

fn with_dl_error<R>(f: impl FnOnce(&mut [u8; DL_ERROR_SIZE]) -> R) -> R {
    DL_ERROR.with(|cell| f(&mut cell.borrow_mut()))
}

/// `snprintf(g_dl_error, 512, …)` write (`:2042,2076`): copies at
/// most 511 bytes plus the terminating NUL; bytes past the NUL are
/// left stale, exactly as C leaves them.
pub fn dl_set_error(bytes: &[u8]) {
    with_dl_error(|buf| {
        let n = bytes.len().min(DL_ERROR_SIZE - 1);
        buf[..n].copy_from_slice(&bytes[..n]);
        buf[n] = 0;
    });
}

/// The `dlerror` intercept's read (`:2065-2066`): if byte 0 is set,
/// return the buffer address and clear byte 0 only; else return 0.
pub fn dl_take_error_addr() -> u64 {
    with_dl_error(|buf| {
        if buf[0] == 0 {
            0
        } else {
            let p = buf.as_mut_ptr();
            buf[0] = 0;
            p as usize as u64
        }
    })
}

/// Error bytes without the NUL (diagnostics/tests).
fn dl_error_snapshot() -> Vec<u8> {
    with_dl_error(|buf| {
        let end = buf
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(DL_ERROR_SIZE - 1);
        buf[..end].to_vec()
    })
}

fn dl_set_error_dlopen_failed(gpath: &[u8]) {
    let mut v = b"dlopen(".to_vec();
    v.extend_from_slice(gpath);
    v.extend_from_slice(b"): tl guest-load failed");
    dl_set_error(&v);
}

fn dl_set_error_dlsym_not_found(name: &[u8]) {
    let mut v = b"dlsym(".to_vec();
    v.extend_from_slice(name);
    v.extend_from_slice(b"): symbol not found in guest image");
    dl_set_error(&v);
}

// ---------------------------------------------------------------------------
// dl_is_system_path (hostcall.c:1480-1482)
// ---------------------------------------------------------------------------

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn dl_is_system_path_bytes(path: &[u8]) -> bool {
    contains_bytes(path, b"/usr/lib/")
        || contains_bytes(path, b"/System/Library/")
        || contains_bytes(path, b"/Library/Apple/")
}

/// Port of `dl_is_system_path`: substring (not prefix) tests for
/// `/usr/lib/`, `/System/Library/`, `/Library/Apple/` — a guest path
/// merely *containing* one of those substrings counts as system.
pub fn dl_is_system_path(path: &CStr) -> bool {
    dl_is_system_path_bytes(path.to_bytes())
}

// ---------------------------------------------------------------------------
// dl_probe_arm64 (hostcall.c:1483-1501)
// ---------------------------------------------------------------------------

/// Probe core over any reader, mirroring C's sequential `fread`s
/// (see the header for the native-endian thin word and the fat
/// 8-byte stride quirk, both preserved).
fn probe_macho_arm64<R: Read>(mut reader: R) -> bool {
    let mut h = [0u8; 4];
    if reader.read_exact(&mut h).is_err() {
        return false;
    }
    if h == MACH_MAGIC_64_BYTES {
        // Thin: next word is cputype, read natively (`fread(&ct,4,1)`).
        let mut b = [0u8; 4];
        if reader.read_exact(&mut b).is_err() {
            return false;
        }
        u32::from_ne_bytes(b) == CPU_TYPE_ARM64
    } else if h == FAT_MAGIC_BYTES {
        let mut nb = [0u8; 4];
        if reader.read_exact(&mut nb).is_err() {
            return false;
        }
        let n = ((nb[0] as u32) << 24)
            | ((nb[1] as u32) << 16)
            | ((nb[2] as u32) << 8)
            | (nb[3] as u32);
        // C: `for (i = 0; i < n && i < 16; i++)`, 8 bytes per step.
        for _ in 0..n.min(DL_FAT_MAX_ARCHES) {
            let mut a = [0u8; 8];
            if reader.read_exact(&mut a).is_err() {
                break;
            }
            let ct = ((a[0] as u32) << 24)
                | ((a[1] as u32) << 16)
                | ((a[2] as u32) << 8)
                | (a[3] as u32);
            if ct == CPU_TYPE_ARM64 {
                return true;
            }
        }
        false
    } else {
        false
    }
}

/// Port of `dl_probe_arm64`: true iff `path` opens and its leading
/// Mach-O words pass the thin/fat arm64 test above.
pub fn dl_probe_arm64(path: &Path) -> bool {
    match File::open(path) {
        Ok(f) => probe_macho_arm64(f),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// dl_read_guest_str (hostcall.c:1560-1564)
// ---------------------------------------------------------------------------

/// Port of `dl_read_guest_str`: copy bytes from guest address
/// `guest_addr` through `rd_mem(…, 1)` until a NUL byte (copied) or
/// `buf.len() - 1` bytes, then force the last byte to 0. An empty
/// buffer returns without writing (C would write `buf[-1]`).
pub fn dl_read_guest_str(guest_addr: u64, buf: &mut [u8]) {
    if buf.is_empty() {
        return;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let c = unsafe { rd_mem(guest_addr.wrapping_add(i as u64), 1) } as u8;
        buf[i] = c;
        if c == 0 {
            break;
        }
        i += 1;
    }
    buf[buf.len() - 1] = 0;
}

/// `dl_read_guest_str` into a fresh buffer of `bufsz` bytes, as an
/// owned `CString` (the intercepts' `gpath[1024]` / `buf[1024]`).
fn read_guest_cstring(guest_addr: u64, bufsz: usize) -> CString {
    let mut buf = vec![0u8; bufsz];
    dl_read_guest_str(guest_addr, &mut buf);
    let end = buf
        .iter()
        .position(|&b| b == 0)
        .unwrap_or_else(|| buf.len().saturating_sub(1));
    // No interior NUL exists before `end` (it is the first), so this
    // only fails defensively.
    CString::new(&buf[..end]).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// dl_resolve_guest_path (hostcall.c:1502-1543)
// ---------------------------------------------------------------------------

/// `snprintf(dst4096, "%s", …)` truncation: at most 4095 bytes.
fn trunc_path_buf(bytes: &[u8]) -> Vec<u8> {
    bytes[..bytes.len().min(DL_PATH_BUF - 1)].to_vec()
}

fn concat3(a: &[u8], b: &[u8], c: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(a.len() + b.len() + c.len());
    v.extend_from_slice(a);
    v.extend_from_slice(b);
    v.extend_from_slice(c);
    v
}

/// `execdir` derivation (`:1520-1522`): the exec path (or `"."`) in a
/// 4096-byte buffer, cut at the last `/` if one exists. `None` is a
/// null `g_guest_exec_path`; `Some(b"")` stays empty.
fn exec_dir_bytes(exec_path: Option<&[u8]>) -> Vec<u8> {
    let mut dir = match exec_path {
        None => b".".to_vec(),
        Some(p) => trunc_path_buf(p),
    };
    if let Some(pos) = dir.iter().rposition(|&b| b == b'/') {
        dir.truncate(pos);
    }
    dir
}

/// Current `g_guest_exec_path` bytes: `None` iff the pointer is null.
fn guest_exec_path_bytes() -> Option<Vec<u8>> {
    let p = unsafe { addr_of!(g_guest_exec_path).read() };
    if p.is_null() {
        None
    } else {
        // SAFETY: the C global is null or the leaked startup string
        // (`main.c:111` via slice 73's context), valid for the copy.
        Some(unsafe { CStr::from_ptr(p) }.to_bytes().to_vec())
    }
}

/// One `DL_TRY` (`:1524`): truncate the candidate to the 4096-byte
/// buffer, require `access(F_OK) == 0`, then require the arm64 probe.
fn try_candidate(raw: &[u8]) -> Option<CString> {
    let cand = CString::new(trunc_path_buf(raw)).ok()?;
    if unsafe { access(cand.as_ptr(), F_OK) } != 0 {
        return None;
    }
    let path = Path::new(OsStr::from_bytes(cand.to_bytes()));
    if dl_probe_arm64(path) {
        Some(cand)
    } else {
        None
    }
}

/// Port of `dl_search_rec` (`:1502-1514`): scan `dir` (no NUL), and
/// recursing into subdirectories at `depth - 1`, for a regular file
/// named `base`; returns its (4096-truncated) joined path bytes.
/// See the header for the exact rules preserved.
fn dl_search_rec(dir: &[u8], depth: c_int, base: &[u8]) -> Option<Vec<u8>> {
    if depth < 0 {
        return None;
    }
    let read_dir = fs::read_dir(Path::new(OsStr::from_bytes(dir))).ok()?;
    for entry in read_dir {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name_os = entry.file_name();
        let name = name_os.as_os_str().as_bytes();
        // C skips "." / ".." explicitly; Rust read_dir never yields
        // them, but the check is kept for parity.
        if name == b"." || name == b".." {
            continue;
        }
        let mut pth = dir.to_vec();
        pth.push(b'/');
        pth.extend_from_slice(name);
        let pth = trunc_path_buf(&pth);
        // C `stat` follows symlinks; `fs::metadata` does too.
        let st = match fs::metadata(Path::new(OsStr::from_bytes(&pth))) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if st.is_file() && name == base {
            return Some(pth);
        }
        if st.is_dir() {
            if let Some(found) = dl_search_rec(&pth, depth - 1, base) {
                return Some(found);
            }
        }
    }
    None
}

/// `dl_resolve_guest_path` core with the exec path supplied
/// directly (`None` = null `g_guest_exec_path`). Returns the owned
/// candidate path (C's `strdup` result; the caller drops instead of
/// `free`s). See the header for the candidate order.
fn dl_resolve_guest_path_with_exec(path: &[u8], exec_path: Option<&[u8]>) -> Option<CString> {
    if path.is_empty() || dl_is_system_path_bytes(path) {
        return None;
    }
    let base = match path.iter().rposition(|&b| b == b'/') {
        Some(i) => &path[i + 1..],
        None => path,
    };
    let execdir = exec_dir_bytes(exec_path);

    let mut candidates: Vec<Vec<u8>> = Vec::new();
    if path[0] == b'/' {
        candidates.push(path.to_vec());
    }
    if path.starts_with(b"@rpath/") {
        let rest = &path[7..];
        candidates.push(concat3(&execdir, b"/../Frameworks/", rest));
        candidates.push(concat3(&execdir, b"/", rest));
    }
    if path.starts_with(b"@executable_path/") {
        candidates.push(concat3(&execdir, b"/", &path[17..]));
    }
    if path.starts_with(b"@loader_path/") {
        candidates.push(concat3(&execdir, b"/", &path[13..]));
    }
    if path[0] != b'/' {
        candidates.push(concat3(&execdir, b"/", path));
        candidates.push(concat3(b"./", path, b""));
    }
    candidates.push(concat3(&execdir, b"/../Frameworks/", base));
    candidates.push(concat3(&execdir, b"/", base));

    for cand in &candidates {
        if let Some(hit) = try_candidate(cand) {
            return Some(hit);
        }
    }

    // Recursive fallback: root is `<execdir>/../..` (`:1539`), depth 4.
    let root = trunc_path_buf(&concat3(&execdir, b"/../..", b""));
    if let Some(found) = dl_search_rec(&root, DL_SEARCH_DEPTH, base) {
        if dl_probe_arm64(Path::new(OsStr::from_bytes(&found))) {
            return CString::new(found).ok();
        }
    }
    None
}

/// Port of `dl_resolve_guest_path` against the live
/// `g_guest_exec_path`: owned path to an arm64 Mach-O for a guest
/// `dlopen` argument, or `None` (caller falls through to the
/// generic host `dlopen`).
pub fn dl_resolve_guest_path(path: &CStr) -> Option<CString> {
    let exec_bytes = guest_exec_path_bytes();
    dl_resolve_guest_path_with_exec(path.to_bytes(), exec_bytes.as_deref())
}

// ---------------------------------------------------------------------------
// Registry operations: find / dedup-acquire / insert / lookup
// (hostcall.c:1544-1559, 2034-2038, 2049-2051)
// ---------------------------------------------------------------------------

/// Port of `dl_find_handle`: newest-first scan under the lock,
/// returning a clone of the image `Arc` (C returns the raw node
/// pointer after unlocking; the `Arc` keeps the never-removed node
/// alive with the same observable effect, and readers then use
/// `syms`/`handle` lock-free as C does).
pub fn dl_find_handle(handle: u64) -> Option<Arc<DlImg>> {
    let images = dl_lock();
    images
        .iter()
        .rev()
        .find(|image| image.handle == handle)
        .cloned()
}

/// The dedup phase of the `dlopen` intercept (`:2034-2038`): under
/// one lock acquisition, find the newest image with this realpath
/// key; if found, bump its refcount and return its handle.
fn dl_acquire_existing(key: &[u8]) -> Option<u64> {
    let images = dl_lock();
    for image in images.iter().rev() {
        if image.realpath.as_slice() == key {
            image.inc_ref();
            return Some(image.handle);
        }
    }
    None
}

/// Publish a freshly loaded image (`:2049-2051`): a *separate* lock
/// acquisition from the dedup check, appending at the tail (scans
/// run newest-first, reproducing C's prepend).
fn dl_insert_image(
    realpath: Vec<u8>,
    handle: u64,
    syms: *mut GuestSym,
    nsyms: c_int,
) -> Arc<DlImg> {
    let image = Arc::new(DlImg::new(realpath, handle, syms, nsyms));
    {
        let mut images = dl_lock();
        images.push(image.clone());
    }
    image
}

/// Port of `dl_lookup_in_image` (`:1551-1559`): exact name first;
/// then, only when the name does not start with `_`, `"_" + name`
/// truncated to 511 chars (C `ubuf[512]`). Returns the guest symbol
/// address or 0. See TODO 2 for the null defences.
pub fn dl_lookup_in_image(image: &DlImg, name: &CStr) -> u64 {
    if image.syms.is_null() || image.nsyms <= 0 {
        return 0;
    }
    // SAFETY: per TODO 2's invariants — `syms` is the stolen capture
    // array with `nsyms` valid entries, never mutated or freed after
    // publish; this image is reached via the registry `Arc`.
    let syms = unsafe { std::slice::from_raw_parts(image.syms, image.nsyms as usize) };
    let want = name.to_bytes();
    for sym in syms {
        if !sym.name.is_null() && unsafe { CStr::from_ptr(sym.name) }.to_bytes() == want {
            return sym.addr;
        }
    }
    if want.first() != Some(&b'_') {
        let mut ub = Vec::with_capacity(DL_ERROR_SIZE);
        ub.push(b'_');
        ub.extend_from_slice(&want[..want.len().min(DL_ERROR_SIZE - 2)]);
        for sym in syms {
            if !sym.name.is_null() && unsafe { CStr::from_ptr(sym.name) }.to_bytes() == ub.as_slice() {
                return sym.addr;
            }
        }
    }
    0
}

/// Dedup key (`:2033`): `realpath(path)` into a 4096-byte buffer when
/// that succeeds, else the candidate bytes verbatim.
fn realpath_key(path: &CStr) -> Vec<u8> {
    let mut rp = [0 as c_char; DL_PATH_BUF];
    let resolved = unsafe { realpath(path.as_ptr(), rp.as_mut_ptr()) };
    if resolved.is_null() {
        path.to_bytes().to_vec()
    } else {
        // SAFETY: `realpath` NUL-terminates the buffer on success.
        unsafe { CStr::from_ptr(rp.as_ptr()) }.to_bytes().to_vec()
    }
}

// ---------------------------------------------------------------------------
// Traces and guest return
// ---------------------------------------------------------------------------

fn trace_dl() -> bool {
    std::env::var_os("TL_TRACE_DL").is_some()
}

/// C `printf("%#llx", v)`: `0` for zero, else `0x…` lowercase.
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

fn guest_return(cpu: &mut Cpu) {
    cpu.pc = unsafe { strip_pac_impl(cpu.x[30]) };
}

// ---------------------------------------------------------------------------
// SDL host shortcut (hostcall.c:2025-2029)
// ---------------------------------------------------------------------------

/// If `gpath` contains `libSDL`, open the host SDL library
/// (`libSDL3` in the string selects the SDL3 path, else SDL2) with
/// `RTLD_NOW | RTLD_GLOBAL` and return its handle — null on host
/// failure, which the intercept still treats as handled. `None`
/// means the shortcut did not fire.
fn dlopen_host_sdl(gpath: &CStr) -> Option<*mut c_void> {
    let bytes = gpath.to_bytes();
    if !contains_bytes(bytes, b"libSDL") {
        return None;
    }
    let host_path: &[u8] = if contains_bytes(bytes, b"libSDL3") {
        b"/usr/local/lib/libSDL3.dylib"
    } else {
        b"/usr/local/lib/libSDL2-2.0.0.dylib"
    };
    let host_c = CString::new(host_path).unwrap_or_default();
    let handle = unsafe { dlopen(host_c.as_ptr(), RTLD_NOW | RTLD_GLOBAL) };
    if trace_dl() {
        eprintln!(
            "tl-run: dlopen({}) -> hostSDL {} handle={:p}",
            gpath.to_string_lossy(),
            String::from_utf8_lossy(host_path),
            handle
        );
    }
    Some(handle)
}

// ---------------------------------------------------------------------------
// Intercepts (hostcall.c:2022-2086)
// ---------------------------------------------------------------------------

/// Which of the four `dlopen`-family intercepts a dispatch name
/// selects. Matching is exact against the bare C spellings only
/// (`:2022,2059,2064,2069`); no leading-underscore variants exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DlIntercept {
    Dlopen,
    Dlclose,
    Dlerror,
    Dlsym,
}

pub fn intercept_for_name(name: &CStr) -> Option<DlIntercept> {
    match name.to_bytes() {
        b"dlopen" => Some(DlIntercept::Dlopen),
        b"dlclose" => Some(DlIntercept::Dlclose),
        b"dlerror" => Some(DlIntercept::Dlerror),
        b"dlsym" => Some(DlIntercept::Dlsym),
        _ => None,
    }
}

/// `dlopen` intercept (`:2022-2058`). `true` = handled (return from
/// dispatch, `pc` set); `false` = fall through to the generic host
/// `dlopen` with `x0`/`x1` untouched (null path, or no arm64
/// candidate resolved).
pub fn handle_dlopen(cpu: &mut Cpu) -> bool {
    if cpu.x[0] == 0 {
        return false;
    }
    let gpath = read_guest_cstring(cpu.x[0], DL_GUEST_STR_BUF);

    if let Some(host_handle) = dlopen_host_sdl(&gpath) {
        cpu.x[0] = host_handle as usize as u64;
        guest_return(cpu);
        return true;
    }

    let Some(hp) = dl_resolve_guest_path(&gpath) else {
        return false;
    };
    let key = realpath_key(&hp);
    if let Some(handle) = dl_acquire_existing(&key) {
        cpu.x[0] = handle;
        guest_return(cpu);
        return true;
    }

    // The registry lock is NOT held here (C unlocks at `:2039`
    // before loading, and never rechecks afterwards) — see header.
    let actual = unsafe { guest_load_image_at_runtime(hp.as_ptr()) };
    if actual == 0 {
        dl_set_error_dlopen_failed(gpath.to_bytes());
        cpu.x[0] = 0;
        guest_return(cpu);
        return true;
    }

    // Steal the capture (`:2047-2048`), in C's order; the loader
    // has already cleared `g_dl_capture_on`.
    let syms = unsafe { addr_of!(g_dl_capture).read() };
    let nsyms = unsafe { addr_of!(g_dl_capture_n).read() };
    unsafe {
        addr_of_mut!(g_dl_capture).write(ptr::null_mut());
        addr_of_mut!(g_dl_capture_n).write(0);
        addr_of_mut!(g_dl_capture_cap).write(0);
    }

    let image = dl_insert_image(key, actual | 1, syms, nsyms);
    if trace_dl() {
        eprintln!(
            "tl-run: dlopen({}) -> guest {} handle={} syms={}",
            gpath.to_string_lossy(),
            hp.to_string_lossy(),
            c_hex(image.handle),
            nsyms
        );
    }
    cpu.x[0] = image.handle;
    guest_return(cpu);
    true
}

/// `dlclose` intercept (`:2059-2063`): guest image → decrement
/// (floor 0), leak everything, `x0 = 0`, handled. Anything else
/// falls through to the generic host `dlclose`.
pub fn handle_dlclose(cpu: &mut Cpu) -> bool {
    let Some(image) = dl_find_handle(cpu.x[0]) else {
        return false;
    };
    image.dec_ref();
    cpu.x[0] = 0;
    guest_return(cpu);
    true
}

/// `dlerror` intercept (`:2064-2068`): always handled. Returns the
/// TLS buffer address (clearing byte 0) or 0.
pub fn handle_dlerror(cpu: &mut Cpu) -> bool {
    cpu.x[0] = dl_take_error_addr();
    guest_return(cpu);
    true
}

/// `dlsym` intercept (`:2069-2086`): always handled. Guest-image
/// handle → per-image lookup (miss sets the error); main handle
/// (`actual | 1`, or 0 when no main image — the `RTLD_DEFAULT`
/// quirk) → global guest lookup with `_` fallback, no error on
/// miss; anything else → `resolve_symbol`.
pub fn handle_dlsym(cpu: &mut Cpu) -> bool {
    let name = read_guest_cstring(cpu.x[1], DL_GUEST_STR_BUF);
    let image = dl_find_handle(cpu.x[0]);
    if trace_dl() {
        eprintln!(
            "tl-run: dlsym(handle={},name={}) guestimg={}",
            c_hex(cpu.x[0]),
            name.to_string_lossy(),
            if image.is_some() { 1 } else { 0 }
        );
    }
    let guest_actual = unsafe { addr_of!(g_guest_image_actual).read() };
    let main_handle = if guest_actual != 0 {
        guest_actual | 1
    } else {
        0
    };

    if let Some(image) = image {
        let ga = dl_lookup_in_image(&image, &name);
        if ga == 0 {
            dl_set_error_dlsym_not_found(name.to_bytes());
        }
        cpu.x[0] = ga;
        guest_return(cpu);
        return true;
    }

    if cpu.x[0] == main_handle {
        let mut ga = unsafe { guest_sym_lookup(name.as_ptr()) };
        if ga == 0 && name.to_bytes().first() != Some(&b'_') {
            // C `ub[1056]` (`:2081`): "_" + name, truncated at 1055.
            let nb = name.to_bytes();
            let mut ub = Vec::with_capacity(DL_DLSYM_UBUF_SIZE);
            ub.push(b'_');
            ub.extend_from_slice(&nb[..nb.len().min(DL_DLSYM_UBUF_SIZE - 2)]);
            let ub_c = CString::new(ub).unwrap_or_default();
            ga = unsafe { guest_sym_lookup(ub_c.as_ptr()) };
        }
        cpu.x[0] = ga;
        guest_return(cpu);
        return true;
    }

    let resolved = unsafe { resolve_symbol(name.as_ptr()) };
    cpu.x[0] = resolved as usize as u64;
    guest_return(cpu);
    true
}

/// Dispatch entry for the four intercepts, in C order. `true` maps
/// to C's `return` (`pc` already set to `strip_pac(x30)`); `false`
/// continues dispatch (unmatched name, or a `dlopen`/`dlclose`
/// fallthrough with `x0`/`pc` untouched).
pub fn try_dl_intercept(cpu: &mut Cpu, name: &CStr) -> bool {
    match intercept_for_name(name) {
        Some(DlIntercept::Dlopen) => handle_dlopen(cpu),
        Some(DlIntercept::Dlclose) => handle_dlclose(cpu),
        Some(DlIntercept::Dlerror) => handle_dlerror(cpu),
        Some(DlIntercept::Dlsym) => handle_dlsym(cpu),
        None => false,
    }
}

/// [`try_dl_intercept`] over this thread's mirrored `CPU`.
pub fn try_dl_intercept_current(name: &CStr) -> bool {
    CPU.with(|cpu| try_dl_intercept(&mut cpu.borrow_mut(), name))
}

// ---------------------------------------------------------------------------
// Tests: pure helpers (probe, paths, lookup, error buffer, names) and
// one temp-directory resolution test. Handler bodies reach C externs
// (rd_mem, strip_pac_impl, loaders) and are exercised at integration.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn name(s: &'static [u8]) -> &'static CStr {
        CStr::from_bytes_with_nul(s).expect("test names are NUL-terminated")
    }

    // ---- dl_probe_arm64 -------------------------------------------------

    #[test]
    fn thin_arm64_and_non_arm64() {
        // CF FA ED FE + native-LE cputype 0x0100000C.
        let arm64: Vec<u8> = vec![0xCF, 0xFA, 0xED, 0xFE, 0x0C, 0x00, 0x00, 0x01];
        assert!(probe_macho_arm64(std::io::Cursor::new(arm64)));
        // x86_64 cputype 0x01000007, native LE.
        let x86_64: Vec<u8> = vec![0xCF, 0xFA, 0xED, 0xFE, 0x07, 0x00, 0x00, 0x01];
        assert!(!probe_macho_arm64(std::io::Cursor::new(x86_64)));
        // Truncated thin (magic only) and short magic both fail.
        assert!(!probe_macho_arm64(std::io::Cursor::new(vec![0xCF, 0xFA, 0xED, 0xFE])));
        assert!(!probe_macho_arm64(std::io::Cursor::new(vec![0xCF, 0xFA, 0xED])));
        assert!(!probe_macho_arm64(std::io::Cursor::new(Vec::<u8>::new())));
    }

    fn fat_arch(ct_be: u32) -> Vec<u8> {
        // 20-byte fat_arch: BE cputype, subtype, offset, size, align.
        let mut v = Vec::with_capacity(20);
        v.extend_from_slice(&ct_be.to_be_bytes());
        v.extend_from_slice(&[0u8; 16]);
        v
    }

    #[test]
    fn fat_arch_positions_under_stride8_and_count_cap() {
        // One arch, arm64 first: word 0 is compared at iteration 0.
        let mut f: Vec<u8> = vec![0xCA, 0xFE, 0xBA, 0xBE];
        f.extend_from_slice(&1u32.to_be_bytes());
        f.extend_from_slice(&fat_arch(CPU_TYPE_ARM64));
        assert!(probe_macho_arm64(std::io::Cursor::new(f)));

        // Two arches, x86_64 first, arm64 second: arch 1's cputype
        // is arch-stream word 5 — the *second* word of iteration 2,
        // never compared (and iteration 2 is past the `i < 2` cap
        // anyway). The C probe misses it; preserved (see header).
        let mut f: Vec<u8> = vec![0xCA, 0xFE, 0xBA, 0xBE];
        f.extend_from_slice(&2u32.to_be_bytes());
        f.extend_from_slice(&fat_arch(0x0100_0007));
        f.extend_from_slice(&fat_arch(CPU_TYPE_ARM64));
        assert!(!probe_macho_arm64(std::io::Cursor::new(f)));

        // Six arches, arm64 at index 2: its cputype is stream word
        // 10, compared at iteration 5 (reached because nfat == 6).
        let mut f: Vec<u8> = vec![0xCA, 0xFE, 0xBA, 0xBE];
        f.extend_from_slice(&6u32.to_be_bytes());
        for ct in [
            0x0100_0007,
            0x0100_0007,
            CPU_TYPE_ARM64,
            0x0100_0007,
            0x0100_0007,
            0x0100_0007,
        ] {
            f.extend_from_slice(&fat_arch(ct));
        }
        assert!(probe_macho_arm64(std::io::Cursor::new(f)));

        // Two x86 arches: no arm64 word anywhere.
        let mut f: Vec<u8> = vec![0xCA, 0xFE, 0xBA, 0xBE];
        f.extend_from_slice(&2u32.to_be_bytes());
        f.extend_from_slice(&fat_arch(0x0100_0007));
        f.extend_from_slice(&fat_arch(0x0100_0007));
        assert!(!probe_macho_arm64(std::io::Cursor::new(f)));
    }

    #[test]
    fn fat_stride8_quirk_offset_word_false_positive() {
        // C strides 8 bytes, so iteration 1 reads arch0's offset
        // word as if it were a cputype: BE 0x0100000C there makes
        // the probe say arm64 for a fat x86-only file (nfat = 2 so
        // iteration 1 runs at all). Preserved.
        let mut f: Vec<u8> = vec![0xCA, 0xFE, 0xBA, 0xBE];
        f.extend_from_slice(&2u32.to_be_bytes());
        f.extend_from_slice(&0x0100_0007u32.to_be_bytes()); // cputype x86_64
        f.extend_from_slice(&[0u8; 4]); // subtype
        f.extend_from_slice(&CPU_TYPE_ARM64.to_be_bytes()); // offset field
        f.extend_from_slice(&[0u8; 8]); // size + align
        assert!(probe_macho_arm64(std::io::Cursor::new(f)));

        // Truncated fat: valid first arch (x86) then EOF breaks loop.
        let mut f: Vec<u8> = vec![0xCA, 0xFE, 0xBA, 0xBE];
        f.extend_from_slice(&16u32.to_be_bytes());
        f.extend_from_slice(&fat_arch(0x0100_0007));
        assert!(!probe_macho_arm64(std::io::Cursor::new(f)));
    }

    #[test]
    fn probe_missing_file_is_false() {
        assert!(!dl_probe_arm64(Path::new("/nonexistent-tl-slice72/x.dylib")));
    }

    // ---- dl_is_system_path ----------------------------------------------

    #[test]
    fn system_path_is_substring_not_prefix() {
        let sys = |s: &str| dl_is_system_path(&CString::new(s).unwrap());
        assert!(sys("/usr/lib/libSystem.B.dylib"));
        assert!(sys("/opt/payload/usr/lib/libx.dylib"));
        assert!(sys("/System/Library/Frameworks/CoreFoundation.framework"));
        assert!(sys("/Library/Apple/usr/libexec/oah/libRosetta"));
        assert!(!sys("/usr/local/lib/libSDL2-2.0.0.dylib"));
        assert!(!sys("/Library/AppleX/File"));
        assert!(!sys("usr/lib/relative.dylib"));
        assert!(!sys(""));
    }

    // ---- execdir derivation / truncation --------------------------------

    #[test]
    fn exec_dir_bytes_quirks() {
        assert_eq!(&exec_dir_bytes(None)[..], b".");
        assert_eq!(&exec_dir_bytes(Some(b"/a/b/prog"))[..], b"/a/b");
        assert_eq!(&exec_dir_bytes(Some(b"/prog"))[..], b"");
        assert_eq!(&exec_dir_bytes(Some(b"prog"))[..], b"prog");
        assert_eq!(&exec_dir_bytes(Some(b""))[..], b"");
        assert_eq!(&exec_dir_bytes(Some(b"/a/b/"))[..], b"/a/b");
    }

    #[test]
    fn trunc_path_buf_caps_at_4095() {
        let long = vec![b'a'; 5000];
        assert_eq!(trunc_path_buf(&long).len(), DL_PATH_BUF - 1);
        assert_eq!(trunc_path_buf(b"short"), b"short".to_vec());
    }

    // ---- dl_lookup_in_image ---------------------------------------------

    #[test]
    fn lookup_exact_then_underscore_fallback() {
        let n1 = CString::new("_foo").unwrap();
        let n2 = CString::new("bar").unwrap();
        let syms = [
            GuestSym {
                name: n1.as_ptr() as *mut c_char,
                addr: 0x1000,
            },
            GuestSym {
                name: n2.as_ptr() as *mut c_char,
                addr: 0x2000,
            },
        ];
        let image = DlImg::new(
            Vec::new(),
            0x9001,
            syms.as_ptr() as *mut GuestSym,
            syms.len() as c_int,
        );
        let lookup = |s: &str| dl_lookup_in_image(&image, &CString::new(s).unwrap());
        assert_eq!(lookup("_foo"), 0x1000);
        assert_eq!(lookup("bar"), 0x2000);
        assert_eq!(lookup("foo"), 0x1000, "underscore fallback");
        assert_eq!(lookup("_bar"), 0, "no fallback stripping");
        assert_eq!(lookup("missing"), 0);
        assert_eq!(lookup(""), 0);
    }

    #[test]
    fn lookup_null_syms_is_zero() {
        let image = DlImg::new(Vec::new(), 1, ptr::null_mut(), 0);
        assert_eq!(
            dl_lookup_in_image(&image, &CString::new("foo").unwrap()),
            0
        );
    }

    // ---- dlerror buffer ---------------------------------------------------

    #[test]
    fn error_take_clears_first_byte_and_second_returns_zero() {
        dl_set_error(b"hello");
        assert_eq!(dl_error_snapshot().as_slice(), b"hello");
        assert_ne!(dl_take_error_addr(), 0);
        assert_eq!(dl_take_error_addr(), 0, "cleared by the first take");
        assert!(dl_error_snapshot().is_empty());
    }

    #[test]
    fn error_formats_match_c_text() {
        dl_set_error_dlopen_failed(b"/tmp/libx.dylib");
        assert_eq!(
            dl_error_snapshot().as_slice(),
            b"dlopen(/tmp/libx.dylib): tl guest-load failed"
        );
        dl_set_error_dlsym_not_found(b"foo");
        assert_eq!(
            dl_error_snapshot().as_slice(),
            b"dlsym(foo): symbol not found in guest image"
        );
    }

    // ---- name matching ----------------------------------------------------

    #[test]
    fn intercept_names_are_bare_spellings_only() {
        assert_eq!(intercept_for_name(name(b"dlopen\0")), Some(DlIntercept::Dlopen));
        assert_eq!(intercept_for_name(name(b"dlclose\0")), Some(DlIntercept::Dlclose));
        assert_eq!(intercept_for_name(name(b"dlerror\0")), Some(DlIntercept::Dlerror));
        assert_eq!(intercept_for_name(name(b"dlsym\0")), Some(DlIntercept::Dlsym));
        assert_eq!(intercept_for_name(name(b"_dlopen\0")), None);
        assert_eq!(intercept_for_name(name(b"_dlsym\0")), None);
        assert_eq!(intercept_for_name(name(b"dlopenx\0")), None);
        assert_eq!(intercept_for_name(name(b"\0")), None);
    }

    // ---- dl_resolve_guest_path over a temp layout -------------------------

    #[test]
    fn resolve_rpath_executable_and_basename_candidates() {
        let root = std::env::temp_dir().join(format!(
            "tl-slice72-{}-resolve",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let frameworks = root.join("Frameworks");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&frameworks).unwrap();

        let thin: [u8; 8] = [0xCF, 0xFA, 0xED, 0xFE, 0x0C, 0x00, 0x00, 0x01];
        fs::write(frameworks.join("libX.dylib"), thin).unwrap();
        fs::write(bin.join("libX.dylib"), thin).unwrap();
        fs::write(bin.join("libY.dylib"), thin).unwrap();
        fs::write(bin.join("libZ.dylib"), thin).unwrap();

        let exec = bin.join("prog");
        let exec_bytes = exec.as_os_str().as_bytes().to_vec();
        let resolve = |p: &[u8]| {
            dl_resolve_guest_path_with_exec(p, Some(&exec_bytes[..]))
                .map(|c| c.to_bytes().to_vec())
        };

        // @rpath: `bin/../Frameworks/` is tried before `bin/`.
        let hit = resolve(b"@rpath/libX.dylib").expect("@rpath candidate");
        assert!(contains_bytes(&hit, b"/bin/../Frameworks/libX.dylib"));

        // @executable_path: `<execdir>/libY.dylib`.
        let hit = resolve(b"@executable_path/libY.dylib").expect("@executable_path candidate");
        assert!(hit.ends_with(b"bin/libY.dylib"));

        // Absolute miss falls through to the basename tries in execdir.
        let hit = resolve(b"/nonexistent-xyz/libZ.dylib").expect("basename candidate");
        assert!(hit.ends_with(b"bin/libZ.dylib"));

        // Nothing anywhere (candidates + depth-4 search) -> None.
        assert!(resolve(b"@rpath/libMissing72.dylib").is_none());
        // System paths never resolve to a guest image.
        assert!(resolve(b"/usr/lib/libSystem.B.dylib").is_none());

        let _ = fs::remove_dir_all(&root);
    }
}
