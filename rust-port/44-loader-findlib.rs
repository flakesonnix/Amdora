//! Slice 44 — `loader.c`: locating a guest library by install name.
//!
//! C sources ported:
//! - `src/loader.c:487-489` — `is_system_libname()`.
//! - `src/loader.c:490-505` — `search_basename_rec()`.
//! - `src/loader.c:510-535` — `find_guest_lib()` (including its
//!   `TRY_EXPR` macro and the `@rpath` expansion loop).
//! - `src/loader.c:17` / `src/tl.h:116` — the globals it reads,
//!   `char *g_rpaths[16]` and `int g_nrpaths`, declared below as
//!   `extern "C"` statics.
//!
//! Only `std` plus the `extern "C"` declarations below (`access`,
//! `strdup`, and the two globals) are used; no external crates.
//! `path_dirname()` (`loader.c:506-509`, sitting between the functions
//! above) is not part of this slice; it belongs with the
//! `load_guest_deps` caller slice.
//!
//! The idiomatic entry points are [`is_system_libname`] (&str -> bool),
//! [`search_basename_rec`] (-> Option<String>) and
//! [`find_guest_lib_with_rpaths`] / [`find_guest_lib`] (-> Option<String>).
//! `*_c` wrappers at the bottom re-export the exact C signatures under
//! the C symbol names (via `#[export_name]`), returning a libc
//! `strdup`d string the caller frees with `free()`, as in C. On
//! integration, make the C `static`s shared (slice 49 already declares
//! `is_system_libname`/`find_guest_lib` as `extern "C"`) and deduplicate
//! the `g_rpaths`/`g_nrpaths` declarations with slice 45, which declares
//! the same globals.
//!
//! TODOs / preserved C quirks (do not "fix" without diverging from C):
//! - Fallthrough, not early exit: a failed `TRY_EXPR` probe (e.g. an
//!   absolute path that does not exist) does not return; later rules are
//!   still tried — an absolute install name containing
//!   `@@HOMEBREW_...@@` is then tried under `root`, and anything missed
//!   ends in the recursive basename search. Likewise a missed `@rpath`
//!   probe falls through to the literal `loader_dir/@rpath/...` probe.
//! - Homebrew tokens: the text before the token is discarded, only the
//!   first occurrence of each token is used (`strstr`), and
//!   `@@HOMEBREW_CELLAR@@` is probed before `@@HOMEBREW_PREFIX@@`
//!   regardless of their positions in the string.
//! - `@rpath` expansion: only a leading `@rpath/` triggers it. For each
//!   of `g_rpaths[0..g_nrpaths]` it splices the *first*
//!   `@executable_path` and then the *first* `@loader_path` (in that
//!   order, regardless of position, so a `@loader_path` contributed by
//!   the inserted `exec_dir` is itself spliced, while a contributed
//!   `@executable_path` is not re-spliced). If no rpath probe hits it
//!   tries `<loader_dir>/../lib/<base>` then `<exec_dir>/../lib/<base>`.
//! - `@loader_path/...` / `@executable_path/...` install names are
//!   probed only at the prefix; any other non-absolute install name is
//!   finally probed as `<loader_dir>/<install>` verbatim — including
//!   `@rpath/...` names that missed above. Absolute names skip only
//!   that one probe.
//! - Every probe goes through a C `char[4096]` buffer: the formatted
//!   candidate is truncated to 4095 bytes *before* the `access(F_OK)`
//!   test, and the truncated string is what is returned. The rpath
//!   value itself (`rp`/`tmp`) is truncated the same way at each step.
//!   Byte-truncation can split a UTF-8 char inside a >4095-byte path;
//!   here that degrades to U+FFFD via `from_utf8_lossy` where C would
//!   return the raw bytes — only reachable with absurd path lengths.
//! - `access(F_OK)` accepts any existing filesystem object (file,
//!   directory, FIFO, …), not just regular files; a broken symlink
//!   misses. Returned candidates are un-normalised (`..` and `//`
//!   preserved); callers `realpath()` them (`load_guest_deps`).
//! - Basename search: `stat` follows symlinks, so a symlink to a
//!   directory is recursed into (loops are bounded only by `depth`);
//!   a directory *named* `base` is recursed into, not matched.
//!   Depth 6 from `find_guest_lib` searches `root` itself and files in
//!   up to six nested subdirectory levels; deeper files are not seen.
//!   Iteration order is `readdir` order in C / OS order in Rust, so
//!   which of several same-named files wins is filesystem-dependent,
//!   as in C. Non-UTF-8 file names are compared by bytes but rebuilt
//!   lossily into the returned path.
//! - Defensive divergences, only where C would crash or read out of
//!   bounds: null C-string arguments return `None`/0 instead of being
//!   dereferenced; a null or non-UTF-8 `g_rpaths[i]` entry is skipped
//!   (`snprintf("%s", NULL)` is UB); `g_nrpaths` is clamped to
//!   `0..=16` (C trusts the loader invariant); interior NULs in a Rust
//!   `&str` make that probe miss (C strings cannot contain them).

use std::ffi::{c_char, c_int, CStr, CString};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

/// Size of the C stack path buffers (`char cand[4096]` etc.).
pub const PATH_BUF: usize = 4096;
/// Maximum number of `g_rpaths` entries (`char *g_rpaths[16]`).
pub const MAX_RPATHS: usize = 16;
/// Depth of the fallback basename search in `find_guest_lib`.
pub const SEARCH_DEPTH: c_int = 6;

/// `access(2)` mode `F_OK`: existence test, exactly as `TRY_EXPR`.
const F_OK: c_int = 0;

extern "C" {
    /// `char *g_rpaths[16]` (`loader.c:17`, `tl.h:116`): the active
    /// image's `LC_RPATH` entries, `strdup`d by `load_file`.
    static mut g_rpaths: [*mut c_char; MAX_RPATHS];
    /// `int g_nrpaths` (`loader.c:17`, `tl.h:116`): live entry count.
    static mut g_nrpaths: c_int;

    /// `access(path, F_OK)` (`unistd.h`): 0 iff `path` exists.
    fn access(path: *const c_char, mode: c_int) -> c_int;
    /// `strdup(s)` (`string.h`): libc allocation, so the C wrapper's
    /// result can be released with libc `free()` by the caller.
    fn strdup(s: *const c_char) -> *mut c_char;
}

/// `snprintf(buf[4096], ...)` truncation: keep at most 4095 bytes.
fn trunc4095(s: &str) -> String {
    if s.len() <= PATH_BUF - 1 {
        return s.to_owned();
    }
    String::from_utf8_lossy(&s.as_bytes()[..PATH_BUF - 1]).into_owned()
}

/// The C `TRY_EXPR` probe: format-then-truncate (the caller formats),
/// then `access(cand, F_OK) == 0` — on a hit, return the (truncated)
/// candidate, as `strdup(cand)` did.
fn try_candidate(candidate: String) -> Option<String> {
    let cand = trunc4095(&candidate);
    // An interior NUL cannot occur in a C string; treat such a Rust
    // string as a miss rather than silently probing its prefix.
    let cpath = CString::new(cand.as_bytes()).ok()?;
    if unsafe { access(cpath.as_ptr(), F_OK) } == 0 {
        Some(cand)
    } else {
        None
    }
}

/// One `@`-token splice of an rpath: replace the first occurrence of
/// `token` in `rp` with `replacement` (C: `strstr` + `snprintf` into a
/// fresh buffer). Untruncated; the caller applies the C buffer
/// truncation, mirroring `tmp` -> `rp` in the original.
fn splice_first(rp: &str, token: &str, replacement: &str) -> String {
    match rp.find(token) {
        Some(pos) => format!(
            "{}{}{}",
            &rp[..pos],
            replacement,
            &rp[pos + token.len()..]
        ),
        None => rp.to_owned(),
    }
}

/// Port of `is_system_libname(const char *n)` (`loader.c:487-489`):
/// nonzero iff `n` *contains* any of the system-library markers, or is
/// exactly `"libSystem.B.dylib"`. Substring, not prefix, matches — so
/// e.g. `"libSDL2foo"` and `"x/usr/lib/libc++abi.dylib"` both count.
pub fn is_system_libname(name: &str) -> bool {
    name.contains("libSDL2")
        || name.contains("libSDL3")
        || name.contains("/usr/lib/libSystem")
        || name.contains("/usr/lib/libobjc")
        || name.contains("/System/Library/Frameworks/")
        || name.contains("/usr/lib/libc++")
        || name.contains("/usr/lib/libgcc")
        || name == "libSystem.B.dylib"
}

/// Port of `search_basename_rec(dir, depth, base, out, outsz)`
/// (`loader.c:490-505`), returning the found path instead of writing
/// it to `out` (the C-shaped buffer writer is [`search_basename_rec_c`]).
///
/// `depth < 0` finds nothing; `depth == 0` still inspects `dir` itself
/// but does not descend. Entries are visited in OS directory order,
/// skipping `"."`/`".."`. Each child path is built as `dir/name`
/// through the C 4096-byte truncation and `stat`ed (symlinks followed):
/// a regular file whose name byte-equals `base` wins immediately;
/// a directory is recursed into at `depth - 1`. An unreadable `dir`
/// finds nothing, as `opendir` failure does in C.
pub fn search_basename_rec(dir: &str, depth: c_int, base: &str) -> Option<String> {
    if depth < 0 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?; // opendir failure -> 0
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        // C: snprintf(pth, sizeof pth, "%s/%s", dir, e->d_name).
        #[cfg(unix)]
        let name_str = String::from_utf8_lossy(name.as_bytes()).into_owned();
        #[cfg(not(unix))]
        let name_str = name.to_string_lossy().into_owned();
        let pth = trunc4095(&format!("{dir}/{name_str}"));
        let Ok(md) = std::fs::metadata(&pth) else {
            continue; // stat() failure (incl. broken symlink) -> skip
        };
        #[cfg(unix)]
        let name_matches = name.as_bytes() == base.as_bytes(); // strcmp
        #[cfg(not(unix))]
        let name_matches = name_str == base;
        if md.is_file() && name_matches {
            // C: snprintf(out, outsz, "%s", pth) with outsz = 4096 at
            // the find_guest_lib call site; pth is already <= 4095.
            return Some(pth);
        } else if md.is_dir() {
            if let Some(found) = search_basename_rec(&pth, depth - 1, base) {
                return Some(found);
            }
        }
    }
    None
}

/// Port of `find_guest_lib(install, loader_dir, exec_dir, root)`
/// (`loader.c:510-535`) with the rpath list passed explicitly (the C
/// original reads the `g_rpaths`/`g_nrpaths` globals; see
/// [`find_guest_lib`] for that variant). `None` is C's `NULL`.
///
/// Probe order, each through the 4096-byte `TRY_EXPR` truncation +
/// `access(F_OK)` test, first hit wins:
/// 1. absolute `install` verbatim;
/// 2. `@@HOMEBREW_CELLAR@@…`, then `@@HOMEBREW_PREFIX@@…` (text before
///    the token discarded), rebased onto `root`;
/// 3. `@rpath/…`: per rpath (with `@executable_path`/`@loader_path`
///    spliced), then `<loader_dir>/../lib/<base>`, then
///    `<exec_dir>/../lib/<base>`;
/// 4. `@loader_path/…` under `loader_dir`, `@executable_path/…` under
///    `exec_dir`;
/// 5. relative-to-loader: `<loader_dir>/<install>` (non-absolute only);
/// 6. recursive basename search under `root` at depth 6.
pub fn find_guest_lib_with_rpaths(
    install: &str,
    loader_dir: &str,
    exec_dir: &str,
    root: &str,
    rpaths: &[&str],
) -> Option<String> {
    // base = strrchr(install, '/') ? +1 : install   ("" if it ends in '/')
    let base = match install.rfind('/') {
        Some(i) => &install[i + 1..],
        None => install,
    };

    // 1. Absolute paths.
    if install.starts_with('/') {
        if let Some(cand) = try_candidate(install.to_owned()) {
            return Some(cand);
        }
    }

    // 2. Homebrew tokens anywhere in the name, rebased onto root.
    if let Some(pos) = install.find("@@HOMEBREW_CELLAR@@") {
        let suffix = &install[pos + "@@HOMEBREW_CELLAR@@".len()..];
        if let Some(cand) = try_candidate(format!("{root}{suffix}")) {
            return Some(cand);
        }
    }
    if let Some(pos) = install.find("@@HOMEBREW_PREFIX@@") {
        let suffix = &install[pos + "@@HOMEBREW_PREFIX@@".len()..];
        if let Some(cand) = try_candidate(format!("{root}{suffix}")) {
            return Some(cand);
        }
    }

    // 3. @rpath/ expansion over the loader's rpath list.
    if let Some(rest) = install.strip_prefix("@rpath/") {
        for rpath in rpaths {
            // C: rp = trunc4095(g_rpaths[i]); splice @executable_path
            // (first occurrence) into tmp/rp; then @loader_path.
            let mut rp = trunc4095(rpath);
            rp = trunc4095(&splice_first(&rp, "@executable_path", exec_dir));
            rp = trunc4095(&splice_first(&rp, "@loader_path", loader_dir));
            if let Some(cand) = try_candidate(format!("{rp}/{rest}")) {
                return Some(cand);
            }
        }
        if let Some(cand) = try_candidate(format!("{loader_dir}/../lib/{base}")) {
            return Some(cand);
        }
        if let Some(cand) = try_candidate(format!("{exec_dir}/../lib/{base}")) {
            return Some(cand);
        }
    }

    // 4. @loader_path/ and @executable_path/ install names.
    if let Some(rest) = install.strip_prefix("@loader_path/") {
        if let Some(cand) = try_candidate(format!("{loader_dir}/{rest}")) {
            return Some(cand);
        }
    }
    if let Some(rest) = install.strip_prefix("@executable_path/") {
        if let Some(cand) = try_candidate(format!("{exec_dir}/{rest}")) {
            return Some(cand);
        }
    }

    // 5. Relative to the loading image's directory (whole install name).
    if !install.starts_with('/') {
        if let Some(cand) = try_candidate(format!("{loader_dir}/{install}")) {
            return Some(cand);
        }
    }

    // 6. Last resort: recursive basename search under root.
    search_basename_rec(root, SEARCH_DEPTH, base)
}

/// Snapshot of the C globals `g_rpaths[0..g_nrpaths]` as owned strings.
/// Null/non-UTF-8 entries are skipped and the count clamped to the
/// array size — see the module TODO (C trusts both invariants).
fn current_rpaths() -> Vec<String> {
    let n = unsafe { g_nrpaths }.clamp(0, MAX_RPATHS as c_int) as usize;
    (0..n)
        .filter_map(|i| {
            let p = unsafe { g_rpaths[i] };
            if p.is_null() {
                return None;
            }
            unsafe { CStr::from_ptr(p) }.to_str().ok().map(str::to_owned)
        })
        .collect()
}

/// Port of `find_guest_lib` (`loader.c:510-535`) reading the loader
/// globals `g_rpaths`/`g_nrpaths` exactly as C does (re-read on every
/// call, so snapshot-restored rpaths apply). `None` is C's `NULL`.
pub fn find_guest_lib(
    install: &str,
    loader_dir: &str,
    exec_dir: &str,
    root: &str,
) -> Option<String> {
    let rpaths = current_rpaths();
    let refs: Vec<&str> = rpaths.iter().map(String::as_str).collect();
    find_guest_lib_with_rpaths(install, loader_dir, exec_dir, root, &refs)
}

/// `(*const c_char) -> Option<&str>`; null or non-UTF-8 yields `None`
/// (C would dereference/search the bytes — see module TODO).
fn cstr_str<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(p) }.to_str().ok()
}

/// C ABI `is_system_libname`: 1/0 for [`is_system_libname`]
/// (C returns the `strstr` pointer or the `strcmp` result).
#[export_name = "is_system_libname"]
pub extern "C" fn is_system_libname_c(name: *const c_char) -> c_int {
    match cstr_str(name) {
        Some(s) if is_system_libname(s) => 1,
        _ => 0,
    }
}

/// C ABI `search_basename_rec(dir, depth, base, out, outsz) -> int`:
/// 1 and `out` NUL-terminated with the found path (truncated to
/// `outsz - 1` bytes, as `snprintf` does) on a hit, else 0.
#[export_name = "search_basename_rec"]
pub extern "C" fn search_basename_rec_c(
    dir: *const c_char,
    depth: c_int,
    base: *const c_char,
    out: *mut c_char,
    outsz: usize,
) -> c_int {
    let (Some(dir), Some(base)) = (cstr_str(dir), cstr_str(base)) else {
        return 0;
    };
    let Some(found) = search_basename_rec(dir, depth, base) else {
        return 0;
    };
    if !out.is_null() && outsz > 0 {
        let bytes = found.as_bytes();
        let n = bytes.len().min(outsz - 1);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
            *out.add(n) = 0;
        }
    }
    1
}

/// C ABI `find_guest_lib(install, loader_dir, exec_dir, root) -> char*`:
/// a libc-`strdup`d candidate (caller `free()`s it, as the C callers
/// do), or null when nothing is found / an argument is null.
#[export_name = "find_guest_lib"]
pub extern "C" fn find_guest_lib_c(
    install: *const c_char,
    loader_dir: *const c_char,
    exec_dir: *const c_char,
    root: *const c_char,
) -> *mut c_char {
    let (Some(install), Some(loader_dir), Some(exec_dir), Some(root)) = (
        cstr_str(install),
        cstr_str(loader_dir),
        cstr_str(exec_dir),
        cstr_str(root),
    ) else {
        return std::ptr::null_mut();
    };
    let Some(found) = find_guest_lib(install, loader_dir, exec_dir, root) else {
        return std::ptr::null_mut();
    };
    let Ok(cfound) = CString::new(found.as_bytes()) else {
        return std::ptr::null_mut();
    };
    unsafe { strdup(cfound.as_ptr()) }
}
