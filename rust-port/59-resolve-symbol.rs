//! Slice 59 — `hostcall.c`: `resolve_symbol` (guest import resolution).
//!
//! C sources ported:
//! - `src/hostcall.c:71-136` — `resolve_symbol`: the whole function,
//!   in its original lookup order (see [`ResolverState::resolve`]).
//! - `src/hostcall.c:4-6` — `g_imports` / `g_nimports` storage decl,
//!   file-static `g_libsystem`, and `host_stub` (`static long
//!   host_stub(void){ return 0; }`).
//! - `src/hostcall.c:18-19` — `g_imports_lock`, `g_libs[32]` /
//!   `g_nlibs`.
//! - `src/hostcall.c:26-27` — `tl_tlv_bootstrap_impl` decl and the
//!   `tl_tlv_bootstrap_host` wrapper around it.
//! - `src/hostcall.c:67` — `g_libhandles[32]` storage.
//! - `src/tl.h:38,67-72,78,93-94` — `g_trace_imports`, `MAX_IMPORTS`,
//!   `Import`, `g_imports` / `g_nimports` / `g_imports_lock` externs,
//!   `guest_sym_lookup` decl, `g_libs` / `g_libhandles` externs;
//!   `src/memory.c:5` — `g_trace_imports` definition.
//! - Referenced, not ported: `guest_sym_lookup`
//!   (`src/hostcall.c:31-40`, the FNV guest-symbol hash — slice 60),
//!   and `tl_tlv_bootstrap_host` (`src/hostcall.c:27`, wrapping
//!   `tl_tlv_bootstrap_impl` at `src/hostcall.c:1441-1465` — slice 70
//!   exports that wrapper as `#[no_mangle]`).
//!
//! Lookup order preserved exactly from C:
//! 1. import-cache scan (`g_imports[0..g_nimports]`, `strcmp` on the
//!    underscore-stripped name);
//! 2. `_tlv_bootstrap` / `tlv_bootstrap` special case (host wrapper,
//!    cached, no trace);
//! 3. SDL host tier — `strncmp(name, "SDL", 3)`, one-time latched
//!    `dlopen` of libSDL2 then libSDL3, `dlsym` attempts — *before*
//!    the guest lookup, falling through on a miss;
//! 4. guest lookup, then the `"_" + name` variant
//!    (`snprintf` into a 1024-byte buffer, so truncation preserved);
//! 5. host tiers: `stat$INODE64` remap candidates tried per candidate
//!    against libSystem then `RTLD_DEFAULT`, then lazily opened
//!    `g_libs` handles, then a second `RTLD_DEFAULT` sweep;
//! 6. `dyld_stub_binder` maps to `host_stub` (traced as a host hit);
//! 7. unresolved → `host_stub` returning 0, with the unresolved trace.
//! Every non-cache-hit result (including the stub) is cached under
//! the stripped name when the cache has room. The whole resolution
//! runs under `g_imports_lock`, as in C.
//!
//! TODOs (verify before changing behaviour — C semantics are
//! preserved as written, quirks included):
//! - Dedupe the locally defined [`Import`], [`MAX_IMPORTS`], extern
//!   globals and [`ResolveBackend`] wiring with earlier slices (e.g.
//!   slice 01 defines its own `Import` / `g_imports` externs) and
//!   remove the C definitions this slice replaces (`hostcall.c:4-6`,
//!   `:18-19`, `:67`, the function at `:71-136`) at integration —
//!   do not link both copies. `G_LIBSYSTEM` / `SDL2H` / `SDL3H` /
//!   `SDL_TRIED` here are Rust-owned mirrors of C's file-static
//!   `g_libsystem` and the function-local SDL statics.
//! - `guest_sym_lookup` (hostcall.c:31-40, slice 60) and
//!   `tl_tlv_bootstrap_host` (hostcall.c:27, slice 70, which wraps
//!   `tl_tlv_bootstrap_impl` at hostcall.c:1441-1465) belong to other
//!   slices and are declared as externs below (both slices export
//!   them `#[no_mangle]`); at integration this slice's backend must
//!   return slice 70's exported wrapper address, the analogue of
//!   C's file-static `tl_tlv_bootstrap_host`.
//! - Preserved quirks, do not "fix" silently: SDL before guest;
//!   an unresolved name is cached as `host_stub` forever (retrying
//!   libSystem's `dlopen` only happens for *new* names, since the
//!   failure itself is not latched but the stub result is); the
//!   second `RTLD_DEFAULT` sweep is not redundant — `RTLD_GLOBAL`
//!   `dlopen`s of `g_libs` in between can add symbols to the global
//!   scope; the TLV check tests both `"_tlv_bootstrap"` (reachable
//!   only via `"__tlv_bootstrap"`) and `"tlv_bootstrap"`, because the
//!   leading underscore was already stripped once; cache-full still
//!   returns the resolved pointer, just uncached.
//! - `RTLD_DEFAULT` is Darwin's `(void *)-2` on macOS and `NULL` on
//!   Linux (cfg below). `RTLD_NOW` / `RTLD_GLOBAL` happen to agree
//!   (2 / 0x100) on both. All C `dlopen` sites here use
//!   `RTLD_NOW|RTLD_GLOBAL`, encapsulated in `GlobalBackend`.
//! - Trace text mirrors C's `fprintf(stderr, ...)` via `eprintln!`:
//!   `%p` is rendered with Rust's pointer formatting (Darwin
//!   `printf("%p", NULL)` prints `0x0`, as does Rust), `%#llx` via
//!   [`c_hex`]. Symbol names are formatted lossily (UTF-8 lossy);
//!   C `%s` would emit raw bytes — Mach-O symbol names are ASCII in
//!   practice, noted as a divergence for non-UTF-8 names.
//! - Defensive divergences where C is undefined behaviour: a NULL
//!   `sym` returns `host_stub` instead of dereferencing NULL; a NULL
//!   cached import name is skipped instead of crashing `strcmp`; a
//!   negative or over-cap `g_nimports` / `g_nlibs` is clamped instead
//!   of reading out of bounds. `strdup` failure is *not* diverged:
//!   a NULL from `strdup` is stored, exactly as in C.
//! - The lock is held across `dlopen`/`dlsym`/guest lookup exactly as
//!   in C (a `dlopen` initializer re-entering `resolve_symbol` would
//!   deadlock on the non-recursive mutex in both versions).

use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (tl.h:67; hostcall.c:19,67; hostcall.c:82-83,96,103)
// ---------------------------------------------------------------------------

/// `tl.h:67` `#define MAX_IMPORTS 200000`.
pub const MAX_IMPORTS: usize = 200_000;

/// `hostcall.c:19` `char *g_libs[32]` and `hostcall.c:67`
/// `void *g_libhandles[32]` — the size of both arrays.
pub const MAX_LIBS: usize = 32;

/// `RTLD_NOW` (Darwin and Linux agree). Every `dlopen` site in
/// `resolve_symbol` uses `RTLD_NOW|RTLD_GLOBAL` (hostcall.c:82-83,
/// 103, 122).
pub const RTLD_NOW: c_int = 0x2;
/// `RTLD_GLOBAL` (Darwin and Linux agree).
pub const RTLD_GLOBAL: c_int = 0x100;

/// `RTLD_DEFAULT`: `(void *)-2` on Darwin, `NULL` (`0`) on Linux.
#[cfg(target_os = "macos")]
pub const RTLD_DEFAULT: *mut c_void = -2_isize as *mut c_void;
#[cfg(not(target_os = "macos"))]
pub const RTLD_DEFAULT: *mut c_void = ptr::null_mut();

/// libSystem path for the host tier (`hostcall.c:103`).
pub const LIBSYSTEM_PATH: &[u8] = b"/usr/lib/libSystem.B.dylib\0";
/// SDL2 compat library path, opened first (`hostcall.c:82`).
pub const SDL2_PATH: &[u8] = b"/usr/local/lib/libSDL2-2.0.0.dylib\0";
/// SDL3 library path, opened second (`hostcall.c:83`).
pub const SDL3_PATH: &[u8] = b"/usr/local/lib/libSDL3.dylib\0";

/// Size of C's guest-variant buffer (`char tmp[1024]`, hostcall.c:96):
/// the `"_"+name` string, NUL included, truncates at 1023 bytes.
pub const GUEST_TMP_SIZE: usize = 1024;
const GUEST_VARIANT_MAX: usize = GUEST_TMP_SIZE - 1;

// ---------------------------------------------------------------------------
// Shared types, defined locally for this slice (integration TODO above)
// ---------------------------------------------------------------------------

/// `tl.h:69` `typedef struct { char *name; void *fn; int warned; }
/// Import;` (field renamed `fn` -> `func`; C layout unchanged).
/// `name` is a `strdup`'d, leaked, stripped symbol name (or NULL if
/// `strdup` failed, as in C).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Import {
    pub name: *mut c_char,
    pub func: *mut c_void,
    pub warned: c_int,
}

/// Opaque `pthread_mutex_t` (storage stays C-owned; we take its address).
pub type PthreadMutex = c_void;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    // Import cache storage owned by hostcall.c:4,18-19,67 (tl.h:70-72,93-94).
    pub static mut g_imports: [Import; MAX_IMPORTS];
    pub static mut g_nimports: c_int;
    pub static mut g_imports_lock: PthreadMutex;
    pub static mut g_libs: [*mut c_char; MAX_LIBS];
    pub static mut g_nlibs: c_int;
    pub static mut g_libhandles: [*mut c_void; MAX_LIBS];
    // Trace flag owned by memory.c:5 (tl.h:38).
    pub static mut g_trace_imports: bool;

    pub fn pthread_mutex_lock(mutex: *mut c_void) -> c_int;
    pub fn pthread_mutex_unlock(mutex: *mut c_void) -> c_int;

    // Dynamic loading: own declarations as required (no crates).
    pub fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    pub fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;

    pub fn strdup(s: *const c_char) -> *mut c_char;
    pub fn getenv(name: *const c_char) -> *mut c_char;

    /// `hostcall.c:31-40` (referenced, not ported here; slice 60
    /// defines it `#[no_mangle]`).
    pub fn guest_sym_lookup(name: *const c_char) -> u64;
    /// `hostcall.c:27` wrapper around `tl_tlv_bootstrap_impl`
    /// (`hostcall.c:1441-1465`); C `static`, exported `#[no_mangle]`
    /// by slice 70 at integration (referenced, not ported here).
    pub fn tl_tlv_bootstrap_host(desc: *mut c_void) -> *mut c_void;
}

// ---------------------------------------------------------------------------
// host_stub (hostcall.c:6)
// ---------------------------------------------------------------------------

/// `hostcall.c:6` `static long host_stub(void){ return 0; }` — the
/// fallback for `dyld_stub_binder` and unresolved imports.
unsafe extern "C" fn host_stub() -> c_long {
    0
}

fn host_stub_ptr() -> *mut c_void {
    let f: unsafe extern "C" fn() -> c_long = host_stub;
    f as *mut c_void
}

/// Address of the `tl_tlv_bootstrap_host` wrapper (hostcall.c:27;
/// extern above, slice 70) returned for TLV-bootstrap imports.
fn tlv_bootstrap_host_ptr() -> *mut c_void {
    let f: unsafe extern "C" fn(*mut c_void) -> *mut c_void = tl_tlv_bootstrap_host;
    f as *mut c_void
}

// ---------------------------------------------------------------------------
// Pure helpers (name handling, remap table, formatting)
// ---------------------------------------------------------------------------

/// `hostcall.c:73` — strip exactly one leading underscore
/// ("Mach-O leading underscore"). `""` and `"_"` both yield `""`.
pub fn strip_macho_underscore(sym: &[u8]) -> &[u8] {
    if sym.first() == Some(&b'_') {
        &sym[1..]
    } else {
        sym
    }
}

/// `hostcall.c:75` — `!strcmp(name,"_tlv_bootstrap") ||
/// !strcmp(name,"tlv_bootstrap")` on the already-stripped name.
pub fn is_tlv_bootstrap_name(name: &[u8]) -> bool {
    name == b"_tlv_bootstrap" || name == b"tlv_bootstrap"
}

/// `hostcall.c:79` — `!strncmp(name,"SDL",3)`. Byte-prefix equality
/// reproduces `strncmp` here: names derived from a C string contain
/// no interior NUL, and a shorter name cannot match the third byte.
pub fn is_sdl_name(name: &[u8]) -> bool {
    name.starts_with(b"SDL")
}

/// `hostcall.c:105-110` — the `stat$INODE64` remap table, in order.
pub const STAT_REMAP: &[(&[u8], &[u8])] = &[
    (b"stat", b"stat$INODE64"),
    (b"fstat", b"fstat$INODE64"),
    (b"lstat", b"lstat$INODE64"),
    (b"fstatat", b"fstatat$INODE64"),
    (b"stat64", b"stat$INODE64"),
    (b"fstat64", b"fstat$INODE64"),
    (b"lstat64", b"lstat$INODE64"),
    (b"fstatat64", b"fstatat$INODE64"),
    (b"statfs", b"statfs$INODE64"),
    (b"fstatfs", b"fstatfs$INODE64"),
    (b"getfsstat", b"getfsstat$INODE64"),
];

/// First remap-table entry matching `name` (hostcall.c:111-112).
pub fn stat_remap(name: &[u8]) -> Option<&'static [u8]> {
    STAT_REMAP
        .iter()
        .find(|(from, _)| *from == name)
        .map(|(_, to)| *to)
}

/// `hostcall.c:113-115` — lookup candidates: the remapped name first
/// (when the table matches), then the name itself. At most two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostCandidates<'a> {
    buf: [&'a [u8]; 2],
    len: usize,
}

impl<'a> HostCandidates<'a> {
    /// Candidates in C order: `[mapped?, name]`.
    pub fn as_slice(&self) -> &[&'a [u8]] {
        &self.buf[..self.len]
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

pub fn host_candidates<'a>(name: &'a [u8]) -> HostCandidates<'a> {
    match stat_remap(name) {
        Some(mapped) => HostCandidates {
            buf: [mapped, name],
            len: 2,
        },
        None => HostCandidates {
            buf: [name, b""],
            len: 1,
        },
    }
}

/// `hostcall.c:96` — `snprintf(tmp, 1024, "_%s", name)`: `"_" + name`
/// truncated to 1023 bytes (the buffer holds the NUL too).
pub fn underscore_variant(name: &[u8]) -> Vec<u8> {
    let mut variant = Vec::with_capacity(name.len() + 1);
    variant.push(b'_');
    variant.extend_from_slice(name);
    variant.truncate(GUEST_VARIANT_MAX);
    variant
}

/// C `printf("%#llx", v)` rendering: `0x…` lowercase, plain `0` for
/// zero (the `#` flag adds the prefix only for non-zero values).
pub fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// Symbol bytes for a `%s` trace argument. Lossy: see module TODO.
fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Build a `CString` from symbol bytes. Bytes come from C strings and
/// contain no interior NUL; truncating at the first NUL (if any) keeps
/// this total while matching how C would have read the string.
fn cstring_no_nul(bytes: &[u8]) -> CString {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    // The slice contains no NUL by construction, so this cannot fail.
    CString::new(&bytes[..end]).expect("slice truncated at first NUL")
}

/// C `strdup(name)` for a cache entry (hostcall.c:76,91,99,133):
/// freshly allocated, never freed (matching C's leak). A NULL return
/// on allocation failure is stored, exactly as in C.
fn strdup_bytes(name: &[u8]) -> *mut c_char {
    let c = cstring_no_nul(name);
    // SAFETY: `c` is a valid NUL-terminated string.
    unsafe { strdup(c.as_ptr()) }
}

// ---------------------------------------------------------------------------
// Backend seam: everything resolve_symbol needs from the outside world.
// The global binding below wires the real dlopen/dlsym/guest hash and
// trace flag; tests substitute a scripted fake. Method call *order*
// (and how often each is called) is part of the ported semantics.
// ---------------------------------------------------------------------------

pub trait ResolveBackend {
    /// `guest_sym_lookup(name)` (hostcall.c:31-40): guest address or 0.
    /// `name` has no interior NUL.
    fn guest_lookup(&mut self, name: &[u8]) -> u64;

    /// `dlopen(path, RTLD_NOW|RTLD_GLOBAL)` — the flags of every C
    /// call site in this function are encapsulated here.
    fn open_library(&mut self, path: *const c_char) -> *mut c_void;

    /// `dlsym(handle, name)`; `name` has no interior NUL.
    fn lookup_symbol(&mut self, handle: *mut c_void, name: &[u8]) -> *mut c_void;

    /// Current value of `g_trace_imports`; re-read at each C trace
    /// site, matching the C `if (g_trace_imports)` checks.
    fn trace_imports(&self) -> bool;

    /// `getenv("TL_TRACE_DL") != NULL` — presence only, any value.
    /// Called only at the C site (hostcall.c:84, first SDL try).
    fn trace_dl_env(&self) -> bool;

    /// Emit one trace line to stderr (without trailing newline).
    fn emit_trace(&mut self, line: String);

    /// Address of `tl_tlv_bootstrap_host` (hostcall.c:27).
    fn tlv_bootstrap_host(&self) -> *mut c_void;

    /// Address of `host_stub` (hostcall.c:6).
    fn host_stub(&self) -> *mut c_void;
}

/// The real backend: C-owned globals and libc `dlopen`/`dlsym`.
pub struct GlobalBackend;

impl ResolveBackend for GlobalBackend {
    fn guest_lookup(&mut self, name: &[u8]) -> u64 {
        let c = cstring_no_nul(name);
        // SAFETY: `c` is NUL-terminated and outlives the call.
        unsafe { guest_sym_lookup(c.as_ptr()) }
    }

    fn open_library(&mut self, path: *const c_char) -> *mut c_void {
        // SAFETY: `path` is a NUL-terminated literal or a `g_libs`
        // entry passed through verbatim, as in C.
        unsafe { dlopen(path, RTLD_NOW | RTLD_GLOBAL) }
    }

    fn lookup_symbol(&mut self, handle: *mut c_void, name: &[u8]) -> *mut c_void {
        let c = cstring_no_nul(name);
        // SAFETY: `c` is NUL-terminated and outlives the call.
        unsafe { dlsym(handle, c.as_ptr()) }
    }

    fn trace_imports(&self) -> bool {
        // SAFETY: plain C bool read; only gates a diagnostic.
        unsafe { ptr::addr_of!(g_trace_imports).read() }
    }

    fn trace_dl_env(&self) -> bool {
        // SAFETY: string literal is NUL-terminated; result only
        // null-checked, as in C. Re-evaluated on each call.
        unsafe { !getenv(b"TL_TRACE_DL\0".as_ptr().cast::<c_char>()).is_null() }
    }

    fn emit_trace(&mut self, line: String) {
        eprintln!("{line}");
    }

    fn tlv_bootstrap_host(&self) -> *mut c_void {
        tlv_bootstrap_host_ptr()
    }

    fn host_stub(&self) -> *mut c_void {
        host_stub_ptr()
    }
}

// ---------------------------------------------------------------------------
// Resolver state: borrowed views over the C tables plus the handles
// C keeps in statics. The C-ABI wrapper builds one of these over the
// real globals (under g_imports_lock) and syncs the counters and
// static handles back before unlocking.
// ---------------------------------------------------------------------------

pub struct ResolverState<'a> {
    /// Import cache (`g_imports[0..nimports]`; capacity is the slice
    /// length — `MAX_IMPORTS` for the real table, hostcall.c:74).
    pub imports: &'a mut [Import],
    /// Cached import count (`g_nimports`), clamped to `imports.len()`.
    pub nimports: usize,
    /// libSystem handle (`g_libsystem`, hostcall.c:5): NULL until a
    /// successful `dlopen`; retried on every host-tier reach while NULL.
    pub libsystem: *mut c_void,
    /// SDL2 handle (function-local static, hostcall.c:80).
    pub sdl2h: *mut c_void,
    /// SDL3 handle (function-local static, hostcall.c:80).
    pub sdl3h: *mut c_void,
    /// SDL one-time `dlopen` latch (`sdl_tried`, hostcall.c:80-81).
    pub sdl_tried: bool,
    /// Extra library paths (`g_libs[0..g_nlibs]`, hostcall.c:19).
    pub libs: &'a [*mut c_char],
    /// Opened handles parallel to `libs` (`g_libhandles`, hostcall.c:67).
    pub libhandles: &'a mut [*mut c_void],
}

impl<'a> ResolverState<'a> {
    /// Fresh state: empty cache, no library handles opened yet.
    pub fn new(
        imports: &'a mut [Import],
        libs: &'a [*mut c_char],
        libhandles: &'a mut [*mut c_void],
    ) -> Self {
        Self {
            imports,
            nimports: 0,
            libsystem: ptr::null_mut(),
            sdl2h: ptr::null_mut(),
            sdl3h: ptr::null_mut(),
            sdl_tried: false,
            libs,
            libhandles,
        }
    }

    /// State with a pre-loaded cache count, clamped to the table
    /// (the global wrapper clamps the same way; see module TODO).
    pub fn with_nimports(mut self, n: usize) -> Self {
        self.nimports = n.min(self.imports.len());
        self
    }

    /// Step 1 — import-cache scan (hostcall.c:74): first entry whose
    /// stored (stripped) name equals `name` wins.
    fn cache_lookup(&self, name: &[u8]) -> Option<*mut c_void> {
        debug_assert!(self.nimports <= self.imports.len());
        for imp in &self.imports[..self.nimports] {
            if imp.name.is_null() {
                continue; // C would crash in strcmp; see module TODO.
            }
            // SAFETY: cached names are `strdup`'d C strings (or NULL,
            // handled above) that outlive the table.
            let stored = unsafe { CStr::from_ptr(imp.name) }.to_bytes();
            if stored == name {
                return Some(imp.func);
            }
        }
        None
    }

    /// Cache insert (hostcall.c:76,91,99,133): only when
    /// `g_nimports < MAX_IMPORTS`; stores `strdup(name)`, clears
    /// `warned`. No de-duplication — callers reach here only on a
    /// cache miss (under the same lock, as in C).
    fn cache_insert(&mut self, name: &[u8], func: *mut c_void) {
        if self.nimports >= self.imports.len() {
            return;
        }
        let slot = &mut self.imports[self.nimports];
        slot.name = strdup_bytes(name);
        slot.func = func;
        slot.warned = 0;
        self.nimports += 1;
    }

    /// Port of `resolve_symbol(sym)` (hostcall.c:71-136). `sym` is
    /// the original symbol bytes (no NUL); the stripped `name` is
    /// derived once, exactly as C derives it at line 73. Returns the
    /// resolved function pointer (never NULL: the stub fallback).
    pub fn resolve<B: ResolveBackend>(&mut self, sym: &[u8], backend: &mut B) -> *mut c_void {
        let name = strip_macho_underscore(sym);
        let sym_display = lossy(sym);

        // 1. Import cache (hostcall.c:74).
        if let Some(f) = self.cache_lookup(name) {
            return f;
        }

        // 2. _tlv_bootstrap special case (hostcall.c:75-78). No trace.
        if is_tlv_bootstrap_name(name) {
            let f = backend.tlv_bootstrap_host();
            self.cache_insert(name, f);
            return f;
        }

        // 3. SDL host tier, before the guest lookup (hostcall.c:79-94).
        if is_sdl_name(name) {
            if !self.sdl_tried {
                self.sdl_tried = true;
                // Both libraries are attempted unconditionally, in
                // this order, on the first SDL-prefixed symbol (C
                // hostcall.c:81-83). The TL_TRACE_DL line is gated on
                // the environment, not on g_trace_imports (line 84).
                self.sdl2h = backend.open_library(SDL2_PATH.as_ptr().cast::<c_char>());
                self.sdl3h = backend.open_library(SDL3_PATH.as_ptr().cast::<c_char>());
                if backend.trace_dl_env() {
                    backend.emit_trace(format!(
                        "tl-run: host SDL tier compat={:p} sdl3={:p}",
                        self.sdl2h, self.sdl3h
                    ));
                }
            }
            let mut sfn: *mut c_void = ptr::null_mut();
            if !self.sdl2h.is_null() {
                sfn = backend.lookup_symbol(self.sdl2h, name);
            }
            if sfn.is_null() && !self.sdl3h.is_null() {
                sfn = backend.lookup_symbol(self.sdl3h, name);
            }
            if !sfn.is_null() {
                if backend.trace_imports() {
                    backend.emit_trace(format!(
                        "tl-run: import {sym_display} -> hostSDL {sfn:p}"
                    ));
                }
                self.cache_insert(name, sfn);
                return sfn;
            }
            // SDL miss: fall through to the guest lookup (C behaviour).
        }

        // 4. Guest lookup with underscore variants (hostcall.c:95-101).
        {
            let mut ga = backend.guest_lookup(name);
            if ga == 0 {
                ga = backend.guest_lookup(&underscore_variant(name));
            }
            if ga != 0 {
                if backend.trace_imports() {
                    backend.emit_trace(format!(
                        "tl-run: import {sym_display} -> guest {}",
                        c_hex(ga)
                    ));
                }
                let gf = ga as *mut c_void;
                self.cache_insert(name, gf);
                return gf;
            }
        }

        // 5. Host tiers (hostcall.c:102-127).
        let mut func: *mut c_void = ptr::null_mut();
        // libSystem is (re-)opened on every reach while still NULL:
        // the failure is not latched (hostcall.c:103).
        if self.libsystem.is_null() {
            self.libsystem =
                backend.open_library(LIBSYSTEM_PATH.as_ptr().cast::<c_char>());
        }
        {
            let cands = host_candidates(name);
            // Per candidate: libSystem first, then RTLD_DEFAULT,
            // before moving to the next candidate (hostcall.c:116-119).
            for cand in cands.as_slice() {
                if !func.is_null() {
                    break;
                }
                if !self.libsystem.is_null() {
                    func = backend.lookup_symbol(self.libsystem, cand);
                }
                if func.is_null() {
                    func = backend.lookup_symbol(RTLD_DEFAULT, cand);
                }
            }
            // g_libs handles, opened lazily in order and only until
            // found (hostcall.c:120-125).
            if func.is_null() {
                for i in 0..self.libs.len() {
                    if self.libhandles[i].is_null() {
                        self.libhandles[i] =
                            backend.open_library(self.libs[i] as *const c_char);
                    }
                    if !self.libhandles[i].is_null() {
                        for cand in cands.as_slice() {
                            if !func.is_null() {
                                break;
                            }
                            func = backend.lookup_symbol(self.libhandles[i], cand);
                        }
                        if !func.is_null() {
                            break;
                        }
                    }
                }
            }
            // Second RTLD_DEFAULT sweep (hostcall.c:126): the
            // RTLD_GLOBAL dlopens above may have added symbols to
            // the global scope since the first sweep.
            if func.is_null() {
                for cand in cands.as_slice() {
                    if !func.is_null() {
                        break;
                    }
                    func = backend.lookup_symbol(RTLD_DEFAULT, cand);
                }
            }
        }

        // 6. dyld_stub_binder (hostcall.c:128): becomes host_stub and
        // is then traced by the host-hit line below, as in C.
        if func.is_null() && name == b"dyld_stub_binder" {
            func = backend.host_stub();
        }

        // 7. Stub fallback with trace (hostcall.c:129-133).
        if func.is_null() {
            if backend.trace_imports() {
                backend.emit_trace(format!(
                    "tl-run: unresolved import {sym_display} -> stub returning 0"
                ));
            }
            func = backend.host_stub();
        } else if backend.trace_imports() {
            backend.emit_trace(format!(
                "tl-run: import {sym_display} -> host {func:p}"
            ));
        }
        self.cache_insert(name, func);
        func
    }
}

// ---------------------------------------------------------------------------
// C-global binding: Rust-owned mirrors of C's statics (hostcall.c:5,80).
// Only mutated under g_imports_lock (in resolve_symbol below), as in C.
// ---------------------------------------------------------------------------

static mut G_LIBSYSTEM: *mut c_void = ptr::null_mut();
static mut SDL2H: *mut c_void = ptr::null_mut();
static mut SDL3H: *mut c_void = ptr::null_mut();
static mut SDL_TRIED: bool = false;

/// RAII lock on C's `g_imports_lock`. C unlocks explicitly before
/// every return; scoping the guard to the whole resolution preserves
/// that (and also unlocks on panic paths, where C would not).
struct ImportsLockGuard;

impl ImportsLockGuard {
    fn lock() -> Self {
        // SAFETY: address of the C-owned mutex; locked/unlocked in pairs.
        unsafe {
            let _ = pthread_mutex_lock(ptr::addr_of_mut!(g_imports_lock).cast::<c_void>());
        }
        Self
    }
}

impl Drop for ImportsLockGuard {
    fn drop(&mut self) {
        // SAFETY: pairs with `lock()` above.
        unsafe {
            let _ = pthread_mutex_unlock(ptr::addr_of_mut!(g_imports_lock).cast::<c_void>());
        }
    }
}

/// Clamp a C counter to `0..=cap` for slice construction (see the
/// defensive-divergence TODO; C trusts `0 <= n <= cap`).
fn clamp_count(n: c_int, cap: usize) -> usize {
    if n > 0 {
        (n as usize).min(cap)
    } else {
        0
    }
}

/// Port of `void *resolve_symbol(const char *sym)` (hostcall.c:71-136)
/// against the C globals.
///
/// # Safety
/// `sym` must be a valid NUL-terminated C string (or NULL, which
/// returns `host_stub` instead of crashing — see module TODO).
#[no_mangle]
pub unsafe extern "C" fn resolve_symbol(sym: *const c_char) -> *mut c_void {
    if sym.is_null() {
        return host_stub_ptr();
    }
    let _guard = ImportsLockGuard::lock();

    // SAFETY: caller guarantees a NUL-terminated string. The byte
    // slice borrows it for the duration of the resolution, while the
    // imports lock is held — the same window C holds it.
    let sym_bytes = unsafe { CStr::from_ptr(sym) }.to_bytes();

    // SAFETY: every global below is only touched under
    // g_imports_lock, which the guard holds for this whole block.
    // The import/libhandle slices alias the C arrays directly, so
    // entry writes are visible before the unlock, exactly as in C;
    // only the counters and the Rust-owned static handles are copied
    // back at the end (still under the lock).
    let (result, nimports) = unsafe {
        let imports = std::slice::from_raw_parts_mut(
            ptr::addr_of_mut!(g_imports).cast::<Import>(),
            MAX_IMPORTS,
        );
        let libs_count = clamp_count(ptr::addr_of!(g_nlibs).read(), MAX_LIBS);
        let libs = std::slice::from_raw_parts(
            ptr::addr_of!(g_libs).cast::<*mut c_char>(),
            libs_count,
        );
        let libhandles = std::slice::from_raw_parts_mut(
            ptr::addr_of_mut!(g_libhandles).cast::<*mut c_void>(),
            MAX_LIBS,
        );
        let mut state = ResolverState::new(imports, libs, libhandles).with_nimports(
            clamp_count(ptr::addr_of!(g_nimports).read(), MAX_IMPORTS),
        );
        state.libsystem = ptr::addr_of!(G_LIBSYSTEM).read();
        state.sdl2h = ptr::addr_of!(SDL2H).read();
        state.sdl3h = ptr::addr_of!(SDL3H).read();
        state.sdl_tried = ptr::addr_of!(SDL_TRIED).read();

        let mut backend = GlobalBackend;
        let result = state.resolve(sym_bytes, &mut backend);
        let nimports = state.nimports;
        ptr::addr_of_mut!(G_LIBSYSTEM).write(state.libsystem);
        ptr::addr_of_mut!(SDL2H).write(state.sdl2h);
        ptr::addr_of_mut!(SDL3H).write(state.sdl3h);
        ptr::addr_of_mut!(SDL_TRIED).write(state.sdl_tried);
        (result, nimports)
    };
    // SAFETY: still under g_imports_lock (guard drops at scope end).
    unsafe {
        ptr::addr_of_mut!(g_nimports).write(nimports as c_int);
    }
    result
}

// ---------------------------------------------------------------------------
// Tests: pure helpers plus the core resolver over a scripted fake
// backend (call order, lazy opening, caching). The dlopen/dlsym and
// C-global wrappers are exercised only at integration.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn p(v: usize) -> *mut c_void {
        v as *mut c_void
    }

    #[derive(Default)]
    struct FakeBackend {
        guest: Vec<(Vec<u8>, u64)>,
        guest_calls: Vec<Vec<u8>>,
        dlopen_map: Vec<(Vec<u8>, *mut c_void)>,
        dlopen_calls: Vec<Vec<u8>>,
        fail_first_path: Option<Vec<u8>>,
        failed_first_done: bool,
        dlsym_map: Vec<(usize, Vec<u8>, *mut c_void)>,
        dlsym_calls: Vec<(usize, Vec<u8>)>,
        /// `(name, ptr, required prior dlopen path)`: models a symbol
        /// that only appears in RTLD_DEFAULT after a global dlopen.
        late_default: Option<(Vec<u8>, *mut c_void, Vec<u8>)>,
        trace_imports_flag: bool,
        trace_dl_flag: bool,
        trace_dl_calls: usize,
        traces: Vec<String>,
        tlv: *mut c_void,
        stub: *mut c_void,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                tlv: p(0x7000),
                stub: p(0x5700),
                ..Default::default()
            }
        }
    }

    impl ResolveBackend for FakeBackend {
        fn guest_lookup(&mut self, name: &[u8]) -> u64 {
            self.guest_calls.push(name.to_vec());
            self.guest
                .iter()
                .find(|(n, _)| n.as_slice() == name)
                .map(|(_, a)| *a)
                .unwrap_or(0)
        }

        fn open_library(&mut self, path: *const c_char) -> *mut c_void {
            // SAFETY: test callers pass NUL-terminated literals.
            let bytes = unsafe { CStr::from_ptr(path) }.to_bytes().to_vec();
            self.dlopen_calls.push(bytes.clone());
            if let Some(want) = &self.fail_first_path {
                if *want == bytes && !self.failed_first_done {
                    self.failed_first_done = true;
                    return ptr::null_mut();
                }
            }
            self.dlopen_map
                .iter()
                .find(|(path, _)| *path == bytes)
                .map(|(_, h)| *h)
                .unwrap_or(ptr::null_mut())
        }

        fn lookup_symbol(&mut self, handle: *mut c_void, name: &[u8]) -> *mut c_void {
            self.dlsym_calls.push((handle as usize, name.to_vec()));
            if handle == RTLD_DEFAULT {
                if let Some((want_name, want_ptr, need_path)) = &self.late_default {
                    if name == want_name.as_slice()
                        && self.dlopen_calls.iter().any(|c| c == need_path)
                    {
                        return *want_ptr;
                    }
                }
            }
            self.dlsym_map
                .iter()
                .find(|(h, n, _)| *h == handle as usize && n.as_slice() == name)
                .map(|(_, _, found)| *found)
                .unwrap_or(ptr::null_mut())
        }

        fn trace_imports(&self) -> bool {
            self.trace_imports_flag
        }

        fn trace_dl_env(&self) -> bool {
            self.trace_dl_calls += 1;
            self.trace_dl_flag
        }

        fn emit_trace(&mut self, line: String) {
            self.traces.push(line);
        }

        fn tlv_bootstrap_host(&self) -> *mut c_void {
            self.tlv
        }

        fn host_stub(&self) -> *mut c_void {
            self.stub
        }
    }

    fn state<'a>(
        imports: &'a mut [Import],
        libs: &'a [*mut c_char],
        libhandles: &'a mut [*mut c_void],
    ) -> ResolverState<'a> {
        ResolverState::new(imports, libs, libhandles)
    }

    #[test]
    fn strip_one_underscore_only() {
        assert_eq!(strip_macho_underscore(b"_foo"), b"foo");
        assert_eq!(strip_macho_underscore(b"__foo"), b"_foo");
        assert_eq!(strip_macho_underscore(b"foo"), b"foo");
        assert_eq!(strip_macho_underscore(b"_"), b"");
        assert_eq!(strip_macho_underscore(b""), b"");
    }

    #[test]
    fn tlv_and_sdl_name_predicates() {
        assert!(is_tlv_bootstrap_name(b"tlv_bootstrap"));
        assert!(is_tlv_bootstrap_name(b"_tlv_bootstrap"));
        assert!(!is_tlv_bootstrap_name(b"tlv_bootstrap2"));
        assert!(!is_tlv_bootstrap_name(b""));
        assert!(is_sdl_name(b"SDL"));
        assert!(is_sdl_name(b"SDL2_thumb"));
        assert!(!is_sdl_name(b"SD"));
        assert!(!is_sdl_name(b""));
        assert!(!is_sdl_name(b"sdlFoo"));
    }

    #[test]
    fn remap_candidates_mapped_first_then_name() {
        let expected: [(&[u8], &[u8]); 11] = [
            (b"stat", b"stat$INODE64"),
            (b"fstat", b"fstat$INODE64"),
            (b"lstat", b"lstat$INODE64"),
            (b"fstatat", b"fstatat$INODE64"),
            (b"stat64", b"stat$INODE64"),
            (b"fstat64", b"fstat$INODE64"),
            (b"lstat64", b"lstat$INODE64"),
            (b"fstatat64", b"fstatat$INODE64"),
            (b"statfs", b"statfs$INODE64"),
            (b"fstatfs", b"fstatfs$INODE64"),
            (b"getfsstat", b"getfsstat$INODE64"),
        ];
        for (from, to) in expected {
            assert_eq!(stat_remap(from), Some(to.as_slice()));
            assert_eq!(host_candidates(from).as_slice(), &[to, from]);
        }
        assert_eq!(stat_remap(b"printf"), None);
        assert_eq!(host_candidates(b"printf").as_slice(), &[b"printf".as_slice()]);
        assert!(!host_candidates(b"printf").is_empty());
    }

    #[test]
    fn underscore_variant_truncates_like_snprintf_1024() {
        assert_eq!(underscore_variant(b"foo"), b"_foo");
        let long = vec![b'a'; 2000];
        let variant = underscore_variant(&long);
        assert_eq!(variant.len(), 1023);
        assert_eq!(variant[0], b'_');
        assert!(variant[1..].iter().all(|&b| b == b'a'));
    }

    #[test]
    fn c_hex_matches_hash_llx() {
        assert_eq!(c_hex(0), "0");
        assert_eq!(c_hex(0xABC), "0xabc");
    }

    #[test]
    fn cache_hit_returns_without_any_backend_calls() {
        let mut imports = [Import::default(); 4];
        imports[0].name = strdup_bytes(b"foo");
        imports[0].func = p(0x111);
        imports[0].warned = 7;
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles).with_nimports(1);
        let mut be = FakeBackend::new();
        assert_eq!(st.resolve(b"_foo", &mut be), p(0x111));
        assert_eq!(st.nimports, 1);
        assert!(be.guest_calls.is_empty());
        assert!(be.dlopen_calls.is_empty());
        assert!(be.dlsym_calls.is_empty());
        assert!(be.traces.is_empty());
    }

    #[test]
    fn tlv_special_case_both_spellings_and_caches() {
        let mut imports = [Import::default(); 4];
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles);
        let mut be = FakeBackend::new();
        // "_tlv_bootstrap" strips to "tlv_bootstrap"; the cached name
        // is the stripped one, so "__tlv_bootstrap" (name
        // "_tlv_bootstrap") misses the cache and re-enters the case.
        assert_eq!(st.resolve(b"_tlv_bootstrap", &mut be), p(0x7000));
        assert_eq!(st.resolve(b"__tlv_bootstrap", &mut be), p(0x7000));
        assert_eq!(st.nimports, 2);
        assert_eq!(st.imports[0].warned, 0);
        assert!(be.guest_calls.is_empty());
        assert!(be.dlopen_calls.is_empty());
        // Third time: cache hit on the stripped name.
        assert_eq!(st.resolve(b"_tlv_bootstrap", &mut be), p(0x7000));
        assert_eq!(st.nimports, 2);
    }

    #[test]
    fn sdl_tier_before_guest_opened_once_with_trace_dl_line() {
        let sdl2 = p(0x2000);
        let sdl3 = p(0x3000);
        let mut imports = [Import::default(); 8];
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles);
        let mut be = FakeBackend::new();
        be.trace_dl_flag = true; // g_trace_imports stays false.
        be.dlopen_map = vec![
            (SDL2_PATH[..SDL2_PATH.len() - 1].to_vec(), sdl2),
            (SDL3_PATH[..SDL3_PATH.len() - 1].to_vec(), sdl3),
        ];
        be.dlsym_map = vec![
            (sdl2 as usize, b"SDLFoo".to_vec(), p(0x222)),
            (sdl3 as usize, b"SDLBar".to_vec(), p(0x333)),
        ];
        be.guest = vec![(b"SDLFoo".to_vec(), 0x999)]; // must not be consulted
        assert_eq!(st.resolve(b"_SDLFoo", &mut be), p(0x222));
        assert_eq!(st.resolve(b"SDLBar", &mut be), p(0x333));
        // Both libraries opened exactly once, SDL2 first, even though
        // the first symbol already resolved via SDL2.
        assert_eq!(
            be.dlopen_calls,
            vec![
                SDL2_PATH[..SDL2_PATH.len() - 1].to_vec(),
                SDL3_PATH[..SDL3_PATH.len() - 1].to_vec(),
            ]
        );
        assert_eq!(be.trace_dl_calls, 1);
        assert!(be.guest_calls.is_empty(), "SDL tier precedes guest lookup");
        // TL_TRACE_DL line only (g_trace_imports false: no import lines).
        assert_eq!(
            be.traces,
            vec![format!(
                "tl-run: host SDL tier compat={:p} sdl3={:p}",
                sdl2, sdl3
            )]
        );
    }

    #[test]
    fn sdl_miss_falls_through_to_guest() {
        let mut imports = [Import::default(); 4];
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles);
        let mut be = FakeBackend::new();
        be.guest = vec![(b"SDLThing".to_vec(), 0x888)];
        // No dlopen entries: both SDL handles NULL, guest still wins.
        assert_eq!(st.resolve(b"SDLThing", &mut be), p(0x888));
        assert_eq!(be.guest_calls, vec![b"SDLThing".to_vec()]);
    }

    #[test]
    fn guest_underscore_variant_fallback_and_trace() {
        let mut imports = [Import::default(); 4];
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles);
        let mut be = FakeBackend::new();
        be.trace_imports_flag = true;
        be.guest = vec![(b"_foo".to_vec(), 0x333)];
        // sym "_foo" -> name "foo" (miss) -> "_foo" (hit).
        assert_eq!(st.resolve(b"_foo", &mut be), p(0x333));
        assert_eq!(
            be.guest_calls,
            vec![b"foo".to_vec(), b"_foo".to_vec()]
        );
        assert_eq!(
            be.traces,
            vec!["tl-run: import _foo -> guest 0x333".to_string()]
        );
        assert_eq!(st.nimports, 1);
        assert_eq!(st.imports[0].func, p(0x333));
    }

    #[test]
    fn host_tier_per_candidate_libsystem_then_default() {
        let libsys = p(0x4000);
        let mut imports = [Import::default(); 4];
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles);
        let mut be = FakeBackend::new();
        be.trace_imports_flag = true;
        be.dlopen_map = vec![(LIBSYSTEM_PATH[..LIBSYSTEM_PATH.len() - 1].to_vec(), libsys)];
        // Only the unmapped "stat" exists, in RTLD_DEFAULT.
        be.dlsym_map = vec![(RTLD_DEFAULT as usize, b"stat".to_vec(), p(0x444))];
        assert_eq!(st.resolve(b"stat", &mut be), p(0x444));
        assert_eq!(
            be.dlsym_calls,
            vec![
                (libsys as usize, b"stat$INODE64".to_vec()),
                (RTLD_DEFAULT as usize, b"stat$INODE64".to_vec()),
                (libsys as usize, b"stat".to_vec()),
                (RTLD_DEFAULT as usize, b"stat".to_vec()),
            ]
        );
        assert_eq!(
            be.traces,
            vec![format!("tl-run: import stat -> host {:p}", p(0x444))]
        );
    }

    #[test]
    fn g_libs_tier_opens_lazily_in_order() {
        let libsys = p(0x4000);
        let h2 = p(0x5000);
        let h3 = p(0x6000);
        let liba = CString::new("/tmp/libA.dylib").unwrap().into_raw();
        let libb = CString::new("/tmp/libB.dylib").unwrap().into_raw();
        let libs: [*mut c_char; 2] = [liba, libb];
        let mut imports = [Import::default(); 4];
        // libA already open (no dlopen for it); libB opened on demand.
        let mut handles = [h2, ptr::null_mut()];
        let mut st = state(&mut imports, &libs, &mut handles);
        let mut be = FakeBackend::new();
        be.dlopen_map = vec![
            (LIBSYSTEM_PATH[..LIBSYSTEM_PATH.len() - 1].to_vec(), libsys),
            (b"/tmp/libB.dylib".to_vec(), h3),
        ];
        be.dlsym_map = vec![(h3 as usize, b"libfoo_func".to_vec(), p(0x555))];
        assert_eq!(st.resolve(b"libfoo_func", &mut be), p(0x555));
        assert_eq!(
            be.dlopen_calls,
            vec![
                LIBSYSTEM_PATH[..LIBSYSTEM_PATH.len() - 1].to_vec(),
                b"/tmp/libB.dylib".to_vec(),
            ]
        );
        assert_eq!(st.libhandles[1], h3);
    }

    #[test]
    fn second_rtld_default_sweep_after_global_dlopen() {
        let libsys = p(0x4000);
        let extra = p(0x6100);
        let libx = CString::new("/tmp/libX.dylib").unwrap().into_raw();
        let libs: [*mut c_char; 1] = [libx];
        let mut imports = [Import::default(); 4];
        let mut handles = [ptr::null_mut()];
        let mut st = state(&mut imports, &libs, &mut handles);
        let mut be = FakeBackend::new();
        be.dlopen_map = vec![
            (LIBSYSTEM_PATH[..LIBSYSTEM_PATH.len() - 1].to_vec(), libsys),
            (b"/tmp/libX.dylib".to_vec(), extra),
        ];
        // "late_func" is in RTLD_DEFAULT only after libX's dlopen.
        be.late_default = Some((
            b"late_func".to_vec(),
            p(0x666),
            b"/tmp/libX.dylib".to_vec(),
        ));
        assert_eq!(st.resolve(b"late_func", &mut be), p(0x666));
        let default_calls = be
            .dlsym_calls
            .iter()
            .filter(|(h, n)| *h == RTLD_DEFAULT as usize && n.as_slice() == b"late_func".as_slice())
            .count();
        assert_eq!(default_calls, 2, "first sweep + second sweep after dlopen");
    }

    #[test]
    fn dyld_stub_binder_maps_to_stub_traced_as_host() {
        let mut imports = [Import::default(); 4];
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles);
        let mut be = FakeBackend::new();
        be.trace_imports_flag = true;
        assert_eq!(st.resolve(b"dyld_stub_binder", &mut be), p(0x5700));
        assert_eq!(
            be.traces,
            vec![format!(
                "tl-run: import dyld_stub_binder -> host {:p}",
                p(0x5700)
            )]
        );
    }

    #[test]
    fn unresolved_stub_is_cached_with_unresolved_trace() {
        let mut imports = [Import::default(); 4];
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles);
        let mut be = FakeBackend::new();
        be.trace_imports_flag = true;
        assert_eq!(st.resolve(b"_nosuch", &mut be), p(0x5700));
        assert_eq!(
            be.traces,
            vec!["tl-run: unresolved import _nosuch -> stub returning 0".to_string()]
        );
        let guest_calls = be.guest_calls.len();
        let dlsym_calls = be.dlsym_calls.len();
        // Cached stub: no further lookups, no further traces.
        assert_eq!(st.resolve(b"nosuch", &mut be), p(0x5700));
        assert_eq!(be.guest_calls.len(), guest_calls);
        assert_eq!(be.dlsym_calls.len(), dlsym_calls);
        assert_eq!(be.traces.len(), 1);
    }

    #[test]
    fn libsystem_dlopen_failure_is_retried_for_new_names() {
        let libsys = p(0x4000);
        let mut imports = [Import::default(); 8];
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles);
        let mut be = FakeBackend::new();
        be.fail_first_path =
            Some(LIBSYSTEM_PATH[..LIBSYSTEM_PATH.len() - 1].to_vec());
        be.dlopen_map = vec![(LIBSYSTEM_PATH[..LIBSYSTEM_PATH.len() - 1].to_vec(), libsys)];
        be.dlsym_map = vec![(libsys as usize, b"func2".to_vec(), p(0x777))];
        // First name: dlopen fails (not latched), func1 unresolved.
        assert_eq!(st.resolve(b"func1", &mut be), p(0x5700));
        // Second (uncached) name: dlopen retried and now succeeds.
        assert_eq!(st.resolve(b"func2", &mut be), p(0x777));
        assert_eq!(
            be.dlopen_calls
                .iter()
                .filter(|c| c.as_slice() == &LIBSYSTEM_PATH[..LIBSYSTEM_PATH.len() - 1])
                .count(),
            2
        );
    }

    #[test]
    fn cache_full_still_returns_without_inserting() {
        let mut imports = [Import::default(); 1];
        imports[0].name = strdup_bytes(b"other");
        imports[0].func = p(0x111);
        let mut handles = [ptr::null_mut(); 2];
        let mut st = state(&mut imports, &[], &mut handles).with_nimports(1);
        let mut be = FakeBackend::new();
        be.guest = vec![(b"gold".to_vec(), 0x999)];
        assert_eq!(st.resolve(b"gold", &mut be), p(0x999));
        assert_eq!(st.nimports, 1, "full cache: resolved but not inserted");
        assert_eq!(st.imports[0].func, p(0x111));
    }
}
