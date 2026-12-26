//! Slice 49 — `loader.c`: runtime guest-image loading for `dlopen`.
//!
//! C sources ported:
//! - `src/loader.c:582-631` — `rt_recurse()` and
//!   `guest_load_image_at_runtime()`: recursively load the guest image
//!   named by a `dlopen` intercept plus its non-system dependencies,
//!   capture the first image's exports for the per-image `dlsym`
//!   table, resolve deferred re-exports, apply binds (`dep_phase2`)
//!   dependencies-first, then run each image's initializers.
//! - `src/loader.c:395-405` — `LoaderSnap` layout, reproduced locally
//!   below as `LoaderSnap` (only `libs`/`nlibs`, `image_actual` and
//!   `inits`/`ninits` are read by this slice; the remaining fields are
//!   kept, in order, so the layout matches the C allocation made by
//!   `dep_phase1`).
//! - Dependency declarations, from the C call sites / `src/tl.h`:
//!   `dep_phase1` (`loader.c:433-447`), `dep_phase2` (`loader.c:448-486`),
//!   `resolve_reexports` (`loader.c:287-299`), `is_system_libname`
//!   (`loader.c:487-489`), `path_dirname` (`loader.c:506-509`),
//!   `find_guest_lib` (`loader.c:510-535`), `run_guest_fn2`
//!   (`tl.h:89`, `hostcall.c:1406`), and the globals `g_nlibs`
//!   (`tl.h:93`), `g_dl_capture{,_n,_cap,_on}` (`tl.h:124-125`,
//!   storage in `hostcall.c:41`) and `g_guest_exec_path`
//!   (`tl.h:126`, storage in `hostcall.c:68`).
//!
//! These helpers belong to other slices; here they are only declared
//! as `extern "C"`. Only `std` is used — no external crates.
//!
//! TODOs / preserved C quirks (do not "fix" without diverging from C):
//! - In C all of `dep_phase1`, `dep_phase2`, `resolve_reexports`,
//!   `is_system_libname`, `path_dirname` and `find_guest_lib` are
//!   `static`. On integration they must be made shared (or ported) for
//!   the `extern "C"` declarations below to link; deduplicate the
//!   local `LoaderSnap`/`GuestSym` with the slice that ports
//!   `snap_save`/`snap_restore`/`dep_phase1`/`dep_phase2`.
//! - Capture arming is top-level only: `capture_first` resets
//!   `g_dl_capture`/`_n`/`_cap` to null/0/0 and sets `_on = 1` around
//!   the root `dep_phase1`, then clears `_on` unconditionally. Resetting
//!   the pointer without `free` leaks any previous capture buffer, as
//!   in C; the `dlopen` handler in `hostcall.c:2047-2048` normally
//!   takes ownership of the buffer after a successful load, but on a
//!   failed load nothing consumes it. Only the root image's exports
//!   are captured (recursive calls pass `capture_first = false`);
//!   dependencies still register in the global guest-symbol table via
//!   `dep_phase1`, they just are not captured for per-image `dlsym`.
//! - The capture globals are plain process globals in C, accessed
//!   without locking here (the `hostcall.c` handler drops its
//!   `g_dl_lock` before calling `guest_load_image_at_runtime`), so
//!   concurrent `dlopen`s can race on them exactly as in C.
//! - Visited-set dedup: the key is `realpath(path)` when that succeeds,
//!   else `path` verbatim, and it is recorded *before* `dep_phase1`
//!   runs — a path whose phase 1 fails is still "visited" and is not
//!   retried within the same load closure (a later `dlopen` call
//!   starts with a fresh set and does retry). A duplicate returns
//!   success (C `1`) without reloading.
//! - Caps are checked before dedup, in C order: `depth > 6`,
//!   snapshots `>= 32`, visited `>= 32` all fail (C `0`). Depths 0..=6
//!   load; children at depth 7 are refused. Recursive callers ignore
//!   the result, so a truncated/refused dependency does not fail the
//!   overall load — only failure of the root call propagates.
//! - `before = g_nlibs` is captured before phase 1; `dep_phase1`
//!   snapshot-restores the loader globals, so the new libraries are
//!   read back from `ds->libs[before..ds->nlibs]` on the snapshot, not
//!   from `g_libs`. System libraries are skipped via
//!   `is_system_libname`; the root path itself is never so checked.
//! - `exec_dir` is the dirname of `g_guest_exec_path` if set, else of
//!   the requested path; `root` is `exec_dir/../..` (two levels, as in
//!   C here — note `load_guest_deps` uses three levels). Preserved.
//! - `resolve_reexports()` runs after the whole closure is phase-1
//!   loaded and before any phase 2 binds. `actual` is
//!   `snaps[0].image_actual`, read after that, before phase 2.
//! - Phase 2 runs in reverse load order (dependencies first). On the
//!   first failure it prints the same message naming the *requested*
//!   path and returns 0 immediately: binds already applied to later
//!   snapshots stay applied, no initializers run at all, and no
//!   `LoaderSnap` is freed. On success, initializers run in reverse
//!   snapshot order, each snapshot's `inits` in list order, via
//!   `run_guest_fn2(init, 0, 0)` with the return code ignored.
//! - Snapshots are intentionally never freed (C comment: guest
//!   mappings/exports persist for process life); partial closures
//!   from failed loads leak the same way. This port likewise never
//!   `free`s a `LoaderSnap`. It does drop its own `Vec`/`CString`
//!   visited bookkeeping at return, where C leaks the `strdup`d
//!   visited strings too — observable only as memory use, since
//!   nothing references the visited strings after the call.
//! - Diagnostics use `eprintln!` instead of `fprintf(stderr, ...)`;
//!   the trace prints the address as `0x{:x}` to reproduce C's
//!   `%#llx` (including `0` → `0x0`). `TL_TRACE_DL` is tested with
//!   `env::var_os(..).is_some()`, matching C `getenv(...) != NULL`
//!   (set-but-empty still traces).
//! - `realpath` still writes into a 4096-byte stack buffer, as in C
//!   (a resolved path that long would overflow it there too); consider
//!   `PATH_MAX`/`canonicalize` when integrating.
//! - Defensive divergences that only trigger where C would crash or
//!   read out of bounds (unreachable under the loader invariants that
//!   `nlibs <= 32` and `ninits <= 256`): a null `ds->libs[j]` is
//!   skipped instead of passed to `strstr`, `ninits` is clamped to
//!   the snapshot array, and an empty snapshot list after a
//!   "successful" recursion returns 0 instead of reading `snaps[0]`.

use std::ffi::{c_char, c_int, c_void, CStr, CString};

/// Maximum recursion depth for dependency loading (C: `depth > 6`).
pub const RT_MAX_DEPTH: c_int = 6;
/// Maximum snapshots in one runtime load closure (C: `snaps[32]`).
pub const RT_MAX_SNAPS: usize = 32;
/// Maximum visited paths in one runtime load closure (C: `visited[32]`).
pub const RT_MAX_VISITED: usize = 32;
/// Size of the C stack path buffers (`char rp[4096]`, `char root[4096]`).
pub const RT_PATH_BUF: usize = 4096;

/// Per-image symbol captured for `dlsym`, layout-compatible with
/// `GuestSym` in `src/tl.h:73` (`char *name; uint64_t addr;`).
/// Only the type of the `g_dl_capture` buffer matters to this slice.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GuestSym {
    pub name: *mut c_char,
    pub addr: u64,
}

/// Snapshot of one guest image's loader state, layout-compatible with
/// `LoaderSnap` in `src/loader.c:395-405`. `mach_header_64`,
/// `segment_command_64` and `section_64` pointers are opaque here;
/// this slice reads only `libs`/`nlibs`, `image_actual` and
/// `inits`/`ninits`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LoaderSnap {
    pub file: *mut u8,
    pub filesize: usize,
    pub slice_off: u64,
    pub hdr: *const c_void,
    pub segs: [*mut c_void; 64],
    pub nsegs: c_int,
    pub sections: [*mut c_void; 1024],
    pub nsections: c_int,
    pub entry_pref: u64,
    pub image_pref_base: u64,
    pub slide: u64,
    pub image_actual: u64,
    pub routines_init_pref: u64,
    pub chained_off: u32,
    pub chained_size: u32,
    pub bind_off: u32,
    pub bind_size: u32,
    pub weak_off: u32,
    pub weak_size: u32,
    pub lazy_off: u32,
    pub lazy_size: u32,
    pub rebase_off: u32,
    pub rebase_size: u32,
    pub symoff: u32,
    pub nsyms: u32,
    pub stroff: u32,
    pub strsize: u32,
    pub indirect_off: u32,
    pub nindirect: u32,
    pub exports_off: u32,
    pub exports_size: u32,
    pub libs: [*mut c_char; 32],
    pub libhandles: [*mut c_void; 32],
    pub nlibs: c_int,
    pub rpaths: [*mut c_char; 16],
    pub nrpaths: c_int,
    pub inits: [u64; 256],
    pub ninits: c_int,
}

extern "C" {
    /// `g_libs` count in `src/tl.h:93`; read before phase 1 so the
    /// dependency's new entries can be found in its snapshot.
    static mut g_nlibs: c_int;
    /// Per-image `dlsym` capture buffer (`tl.h:124-125`).
    static mut g_dl_capture: *mut GuestSym;
    static mut g_dl_capture_n: c_int;
    static mut g_dl_capture_cap: c_int;
    static mut g_dl_capture_on: c_int;
    /// Main executable path (`tl.h:126`), may be null.
    static mut g_guest_exec_path: *mut c_char;

    /// `src/loader.c:433` — load_file + map + register exports,
    /// returning the image snapshot (loader globals restored), or null.
    fn dep_phase1(path: *const c_char) -> *mut LoaderSnap;
    /// `src/loader.c:448` — apply binds/TLV/ObjC registration and
    /// collect initializers into the snapshot; nonzero on success.
    fn dep_phase2(ds: *mut LoaderSnap) -> c_int;
    /// `src/loader.c:287` — resolve deferred re-export trie entries.
    fn resolve_reexports();
    /// `src/loader.c:487` — nonzero if the name is a system library
    /// the translator handles itself and must not guest-load.
    fn is_system_libname(name: *const c_char) -> c_int;
    /// `src/loader.c:506` — dirname into a fixed buffer ("." if no '/').
    fn path_dirname(path: *const c_char, out: *mut c_char, outsz: usize);
    /// `src/loader.c:510` — resolve an install name to a candidate
    /// path (`strdup`d, caller frees), or null.
    fn find_guest_lib(
        install: *const c_char,
        loader_dir: *const c_char,
        exec_dir: *const c_char,
        root: *const c_char,
    ) -> *mut c_char;
    /// `src/tl.h:89` — run one guest initializer function.
    fn run_guest_fn2(addr: u64, a0: u64, a1: u64) -> i64;

    fn realpath(path: *const c_char, resolved: *mut c_char) -> *mut c_char;
    fn free(ptr: *mut c_void);
}

/// State carried through one runtime load closure: the C fixed arrays
/// `snaps[32]` / `visited[32]` plus their counts, as owned vectors
/// (the `LoaderSnap` pointees stay C-owned and are never freed).
#[derive(Default)]
struct RuntimeLoad {
    snaps: Vec<*mut LoaderSnap>,
    visited: Vec<CString>,
}

/// `path_dirname` into a C stack buffer, copied out as an owned
/// `CString` (truncation at 4095 bytes, as in C).
fn dirname_cstring(path: *const c_char) -> CString {
    let mut buf = [0 as c_char; RT_PATH_BUF];
    unsafe {
        path_dirname(path, buf.as_mut_ptr(), buf.len());
    }
    // path_dirname NUL-terminates via snprintf, so this cannot fail.
    CString::new(unsafe { CStr::from_ptr(buf.as_ptr()) }.to_bytes()).unwrap_or_default()
}

/// C: `snprintf(root, ..., "%s/../..", exec_dir)` into `char[4096]`,
/// so the result is truncated to 4095 bytes.
fn runtime_root(exec_dir: &CStr) -> CString {
    let mut bytes = exec_dir.to_bytes().to_vec();
    bytes.extend_from_slice(b"/../..");
    bytes.truncate(RT_PATH_BUF - 1);
    // No interior NUL: exec_dir is a C string and the suffix has none.
    CString::new(bytes).unwrap_or_default()
}

/// Visited-set key: `realpath(path)` if it succeeds, else `path`
/// verbatim (C copies either with `strdup`).
fn visited_key(path: *const c_char) -> CString {
    let mut rp = [0 as c_char; RT_PATH_BUF];
    let resolved = unsafe { realpath(path, rp.as_mut_ptr()) };
    let key = if resolved.is_null() { path } else { rp.as_ptr() };
    CString::new(unsafe { CStr::from_ptr(key) }.to_bytes()).unwrap_or_default()
}

/// Port of `rt_recurse` (`loader.c:583-607`); C returns 1/0, this
/// returns it as `bool`.
///
/// Guards first (`depth > 6`, snapshot/visited caps at 32), then
/// dedups on the `realpath`-canonicalised key (already-visited is
/// success), records the key, and phase-1 loads `path` — arming the
/// `dlsym` capture around that call only when `capture_first` (the
/// root of the closure). On success the snapshot is appended and each
/// of its new, non-system libraries is located with
/// `find_guest_lib` (relative to `path`'s directory) and recursed
/// into at `depth + 1` with capture off; child results and child
/// failures are ignored, exactly as in C. The candidate path from
/// `find_guest_lib` is `free`d after the recursive call.
fn rt_recurse(
    path: *const c_char,
    state: &mut RuntimeLoad,
    depth: c_int,
    capture_first: bool,
    exec_dir: &CStr,
    root: &CStr,
) -> bool {
    if depth > RT_MAX_DEPTH
        || state.snaps.len() >= RT_MAX_SNAPS
        || state.visited.len() >= RT_MAX_VISITED
    {
        return false;
    }
    let key = visited_key(path);
    if state.visited.iter().any(|v| v.as_c_str() == key.as_c_str()) {
        return true; // already in this load closure
    }
    state.visited.push(key);

    let before = unsafe { g_nlibs };
    let ds = if capture_first {
        unsafe {
            g_dl_capture = std::ptr::null_mut();
            g_dl_capture_n = 0;
            g_dl_capture_cap = 0;
            g_dl_capture_on = 1;
        }
        let ds = unsafe { dep_phase1(path) };
        unsafe {
            g_dl_capture_on = 0;
        }
        if std::env::var_os("TL_TRACE_DL").is_some() {
            let actual = if ds.is_null() {
                0
            } else {
                unsafe { (*ds).image_actual }
            };
            eprintln!(
                "tl-run: dlopen guest-load {} actual=0x{:x} syms(captured)={}",
                unsafe { CStr::from_ptr(path) }.to_string_lossy(),
                actual,
                unsafe { g_dl_capture_n }
            );
        }
        ds
    } else {
        unsafe { dep_phase1(path) }
    };
    if ds.is_null() {
        return false;
    }
    state.snaps.push(ds);

    let depdir = dirname_cstring(path);
    let nlibs = unsafe { (*ds).nlibs };
    for j in before..nlibs {
        // Loader invariant caps nlibs at 32; the range is empty when
        // before >= nlibs, as in C's for loop.
        let Ok(idx) = usize::try_from(j) else {
            continue;
        };
        if idx >= 32 {
            continue;
        }
        let lib = unsafe { (*ds).libs[idx] };
        if lib.is_null() || unsafe { is_system_libname(lib) } != 0 {
            continue;
        }
        let cand = unsafe {
            find_guest_lib(lib, depdir.as_ptr(), exec_dir.as_ptr(), root.as_ptr())
        };
        if !cand.is_null() {
            // Return value intentionally ignored, as in C.
            let _ = rt_recurse(cand, state, depth + 1, false, exec_dir, root);
            unsafe { free(cand as *mut c_void) };
        }
    }
    true
}

/// Port of `guest_load_image_at_runtime` (`loader.c:608-631`).
///
/// Returns the root image's actual (mapped) base address, or 0 on a
/// null path, a failed root load, or a phase-2 bind failure. Loads
/// the image and its dependency closure (phase 1, root exports
/// captured for `dlsym`), resolves re-exports, binds
/// dependencies-first (phase 2), then runs every image's
/// initializers dependencies-first via `run_guest_fn2` (return codes
/// ignored). Snapshots are intentionally leaked: the guest mappings
/// and exports persist for process life.
#[no_mangle]
pub extern "C" fn guest_load_image_at_runtime(path: *const c_char) -> u64 {
    if path.is_null() {
        return 0;
    }
    let exec_src = unsafe {
        if g_guest_exec_path.is_null() {
            path
        } else {
            g_guest_exec_path
        }
    };
    let exec_dir = dirname_cstring(exec_src);
    let root = runtime_root(&exec_dir);

    let mut state = RuntimeLoad::default();
    if !rt_recurse(path, &mut state, 0, true, &exec_dir, &root) {
        return 0;
    }
    unsafe { resolve_reexports() };

    // C reads snaps[0] unconditionally; a successful recursion always
    // appended the root snapshot, so this cannot be empty in bounds.
    let Some(&root_snap) = state.snaps.first() else {
        return 0;
    };
    let actual = unsafe { (*root_snap).image_actual };

    for ds in state.snaps.iter().rev() {
        if unsafe { dep_phase2(*ds) } == 0 {
            eprintln!(
                "tl-run: dlopen: binds failed for {}",
                unsafe { CStr::from_ptr(path) }.to_string_lossy()
            );
            return 0;
        }
    }

    // Snapshots intentionally leaked: guest mappings/exports persist
    // for process life. Initializers run dependencies-first.
    for ds in state.snaps.iter().rev() {
        let ninits = unsafe { (**ds).ninits }.clamp(0, 256) as usize;
        // Return code ignored, as in C (`(void)rc`).
        for &init in unsafe { &(&(**ds).inits)[..ninits] } {
            unsafe { run_guest_fn2(init, 0, 0) };
        }
    }
    actual
}
