//! Slice 41 — `loader.c`: Mach-O exports-trie walk and export
//! registration for the currently loaded guest image.
//!
//! C sources ported:
//! - `src/loader.c:281-285` — `trie_uleb`: bounded ULEB128 reader over a
//!   trie slice (partial value returned at end of input).
//! - `src/loader.c:286` — `g_reexp_names[16384]` /
//!   `g_reexp_imports[16384]` / `g_nreexp`: the deferred re-export list
//!   (here [`REEXPORTS`], zipped into one Vec).
//! - `src/loader.c:287-299` — `resolve_reexports`: deferred re-export
//!   resolution, replaying the C underscore fallbacks exactly.
//! - `src/loader.c:300-335` — `trie_walk`: recursive exports-trie walk
//!   (absolute child offsets, `0x08` REEXPORT / `0x10`
//!   STUB_AND_RESOLVER terminal flags, 1024-byte prefix bound).
//! - `src/loader.c:336-353` — `register_exports_current`: walk the
//!   current image's exports trie (`g_file + g_slice_off +
//!   g_exports_off`, `g_exports_size`, base `g_image_actual`) and add
//!   underscore variants of the symbols it registered.
//! - `src/tl.h:68,73-79` — `MAX_GUEST_SYMS`, `GuestSym`,
//!   `g_guest_syms`/`g_nguest_syms`, `guest_sym_lookup` /
//!   `guest_sym_add` declarations (bodies in `src/hostcall.c:31-66`,
//!   owned by the guest-syms slice; only declared here).
//! - `src/tl.h:105-106,109,115` — loader globals `g_file`,
//!   `g_slice_off`, `g_image_actual`, `g_exports_off` /
//!   `g_exports_size` (storage still C-owned in `loader.c`).
//!
//! Semantics preserved deliberately:
//! - Child offsets in `trie_walk` are absolute from the trie start,
//!   not relative to the current node (`loader.c:332`).
//! - Terminal flags are tested in C order: `0x08` (REEXPORT) wins even
//!   if `0x10` (STUB_AND_RESOLVER) is also set. REEXPORT consumes an
//!   ordinal ULEB (discarded) plus a NUL-terminated import name and
//!   only *defers* `(export_name, import_name)` onto the capped list;
//!   STUB_AND_RESOLVER consumes stub + resolver ULEBs (resolver
//!   discarded) and registers `image_actual + stub`; any other
//!   terminal registers `image_actual + addr`. Additions wrap as
//!   `uint64_t` does (`wrapping_add`).
//! - The prefix bound is `plen + llen >= 1024` and it is a `return`,
//!   not a skip: the truncating node abandons its remaining children
//!   (its caller's loop still continues). Terminal handling only runs
//!   when `term_size > 0`, and its ULEBs are bounded by the whole
//!   trie end, not clamped to `term_start + term_size` — both as in C.
//! - `_`-variant registration is the C direct table append, not a
//!   `guest_sym_add` call: it checks `guest_sym_lookup(alt) == 0` and
//!   the `MAX_GUEST_SYMS` cap, then stores name/addr and increments
//!   `g_nguest_syms` with no hash insertion. The pass re-reads
//!   `g_nguest_syms` per iteration, so appended variants are visited
//!   too (and skipped, as they start with `_`). The debug count is
//!   taken after the pass, so it includes the variants.
//! - `resolve_reexports` tries, in C order: the import name verbatim,
//!   `"_" + import` (truncated to 1023 bytes by the C `tmp[1024]`
//!   `snprintf`) when the import does not start with `_`, else the
//!   import with its leading `_` stripped. The list is never cleared;
//!   repeat calls re-scan it (idempotent via `guest_sym_add`'s
//!   first-wins rule).
//!
//! TODOs (verify at integration; C behaviour is preserved as written,
//! quirks included):
//! - Deduplicate the local `GuestSym`, capacities and `extern` block
//!   with the other slices (guest-sym storage is `hostcall.c:20-21` /
//!   slice 60; loader globals are `loader.c` / slice 98's `LOADER`).
//!   `register_exports_current` is defined `#[no_mangle] extern "C"`
//!   here because `tl.h:121` exports it; do not link this file against
//!   `loader.c`'s copy during the transition.
//! - The deferred list is a local `OnceLock<Mutex<Vec<Reexport>>>`
//!   capped at 16384 with silent drops past the cap, as in C. Slice 98
//!   models the same list with `String` fields; this slice keeps
//!   `Vec<u8>` so non-UTF-8 C bytes survive — reconcile the two at
//!   integration. C collects entries forever (never cleared, g_nreexp
//!   monotonic); preserved. Decide whether a future cleanup may clear
//!   the list after resolving without changing the repeat-scan
//!   behaviour of `loader.c:569,615` call sites.
//! - Underscore variants bypass `guest_sym_add`: no guest-sym hash
//!   slot and no `dl_capture` append, so `guest_sym_lookup("_name")`
//!   keeps returning 0 for them and later passes can append further
//!   duplicates that consume cap slots. Preserved verbatim (see the
//!   audit note in slice 60); routing through `guest_sym_add` would
//!   also change capture behaviour — decide deliberately, not
//!   incidentally.
//! - The C loop's `char tmp[1024]; snprintf(tmp, sizeof tmp, "_")` is dead
//!   (never read) and is omitted; only the `malloc`/`strcpy` alt name
//!   is reproduced (as a leaked `CString`, matching `strdup`
//!   ownership; freed on the C `else` path by dropping it).
//! - Malformed-trie divergences (unreachable for well-formed tries):
//!   C's `strdup(q)` for a REEXPORT import name is unbounded by the
//!   trie end; here the import name stops at the trie end. C's label
//!   scan stopping at `end` forms `lp + 1 == end + 1` and reads a
//!   child offset of 0, re-walking the root once before breaking;
//!   [`trie_uleb`] at `len + 1` reproduces that observable result
//!   (`child_off == 0`, then break) without the out-of-bounds pointer.
//!   `term_start + term_size` saturates here (C pointer arithmetic
//!   would be undefined on overflow). There is still no cycle/depth
//!   guard: a child offset cycle, or zero-length labels, recurse as
//!   in C until stack exhaustion — the only progress bound is the
//!   1024-byte prefix check, which zero-length labels do not feed.
//! - Entry invariant: internal recursion guarantees `plen < 1024`
//!   (the sibling guard runs before recursing). A direct caller
//!   passing `plen >= 1024` gets an early return here; C would write
//!   `prefix[plen] = 0` out of bounds. The caller-owned
//!   `[u8; 1024]` prefix mirrors C's stack buffer: labels are copied
//!   in without a NUL and reads use `..plen`, though the terminal
//!   `prefix[plen] = 0` store is kept to mirror the buffer state.
//! - The exports range is built from `g_file + g_slice_off +
//!   g_exports_off` with length `g_exports_size`, unchecked against
//!   any file size — C never consults `g_filesize` here. Forming the
//!   slice relies on the loader's invariants for that range (see the
//!   SAFETY note in [`register_exports_current`]). The early return
//!   on `g_exports_off == 0` is preserved even though offset 0 is in
//!   principle addressable in the file buffer.
//! - Locking is new: C's re-export arrays are unlocked globals. This
//!   slice snapshots the list under a mutex and drops the lock before
//!   calling `guest_sym_lookup`/`guest_sym_add` (poison is recovered,
//!   matching slice 98's policy). The loader path is effectively
//!   single-threaded, as C assumes.
//! - Debug output goes through `eprintln!` instead of
//!   `fprintf(stderr, ...)` (same text; `TL_DEBUG_INITS` is re-tested
//!   with `getenv` at the original site; buffering may differ).

use std::ffi::{c_char, c_int, CStr, CString};
use std::sync::{Mutex, MutexGuard, OnceLock};

// ---------------------------------------------------------------------------
// Constants and local types (tl.h / loader.c)
// ---------------------------------------------------------------------------

/// `char prefix[1024]` in `register_exports_current` (`loader.c:338`);
/// `trie_walk` returns before a label would make `plen + llen` reach it.
pub const PREFIX_MAX: usize = 1024;

/// `g_reexp_names[16384]` / `g_reexp_imports[16384]` (`loader.c:286`).
pub const MAX_REEXPORTS: usize = 16384;

/// `MAX_GUEST_SYMS` (`tl.h:68`): cap on `g_guest_syms` appends,
/// including the direct underscore-variant append below.
pub const MAX_GUEST_SYMS: usize = 200_000;

/// Export terminal flag: ordinal ULEB + import name (`loader.c:310`).
pub const EXPORT_FLAG_REEXPORT: u64 = 0x08;
/// Export terminal flag: stub + resolver ULEBs (`loader.c:319`).
pub const EXPORT_FLAG_STUB_AND_RESOLVER: u64 = 0x10;

/// `typedef struct { char *name; uint64_t addr; } GuestSym;` (`tl.h:73`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GuestSym {
    /// `strdup`ed, C-owned name (never freed), as in C.
    pub name: *mut c_char,
    pub addr: u64,
}

/// One deferred re-export (`g_reexp_names[i]` + `g_reexp_imports[i]`,
/// `loader.c:286`). Bytes, not `String`: C names are `char*` and are
/// passed through byte-for-byte (see module TODO re slice 98).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reexport {
    /// Export name being defined by the re-export.
    pub export_name: Vec<u8>,
    /// Import name to resolve it from (ordinal discarded, as in C).
    pub import_name: Vec<u8>,
}

/// The deferred re-export list (`g_reexp_*` / `g_nreexp`, file-static
/// in C). Entries are appended by [`trie_walk`] and never removed;
/// appends stop silently at [`MAX_REEXPORTS`].
pub static REEXPORTS: OnceLock<Mutex<Vec<Reexport>>> = OnceLock::new();

/// Accessor for [`REEXPORTS`], initialising it on first use.
pub fn reexports() -> &'static Mutex<Vec<Reexport>> {
    REEXPORTS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Lock [`REEXPORTS`], recovering the contents on poison (C has no
/// poison state; see the module TODO on locking).
fn lock_reexports() -> MutexGuard<'static, Vec<Reexport>> {
    match reexports().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Append one deferred re-export, C-style:
/// `if (g_nreexp < 16384) { ...; g_nreexp++; }` — past the cap the
/// entry is silently dropped.
fn push_reexport(export_name: Vec<u8>, import_name: Vec<u8>) {
    let mut list = lock_reexports();
    if list.len() < MAX_REEXPORTS {
        list.push(Reexport {
            export_name,
            import_name,
        });
    }
}

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    // Loader globals owned by loader.c (tl.h:105-106,109,115).
    pub static mut g_file: *mut u8;
    pub static mut g_slice_off: u64;
    pub static mut g_image_actual: u64;
    pub static mut g_exports_off: u32;
    pub static mut g_exports_size: u32;

    // Guest-symbol registry owned by hostcall.c (tl.h:68,73-79).
    pub static mut g_guest_syms: [GuestSym; MAX_GUEST_SYMS];
    pub static mut g_nguest_syms: c_int;
    pub fn guest_sym_lookup(name: *const c_char) -> u64;
    pub fn guest_sym_add(name: *const c_char, addr: u64);

    pub fn getenv(name: *const c_char) -> *mut c_char;
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `getenv("TL_DEBUG_INITS") != NULL`, evaluated at the C site.
fn debug_inits() -> bool {
    unsafe { !getenv(b"TL_DEBUG_INITS\0".as_ptr().cast::<c_char>()).is_null() }
}

/// The name as a C string sees it: bytes up to the first NUL. Trie
/// labels cannot contain an interior NUL (the scan stops at one), so
/// this only matters for a caller breaking the prefix invariant.
fn c_name_bytes(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

/// `guest_sym_add(name, addr)` for a byte name (copied into a
/// `CString`, as C's `strdup` inside `guest_sym_add` copies it).
fn guest_sym_add_bytes(name: &[u8], addr: u64) {
    if let Ok(cs) = CString::new(c_name_bytes(name)) {
        unsafe { guest_sym_add(cs.as_ptr(), addr) };
    }
}

/// `guest_sym_lookup(name)` for a byte name; 0 on the unreachable
/// interior-NUL error path (the name is pre-truncated at any NUL).
fn guest_sym_lookup_bytes(name: &[u8]) -> u64 {
    match CString::new(c_name_bytes(name)) {
        Ok(cs) => unsafe { guest_sym_lookup(cs.as_ptr()) },
        Err(_) => 0,
    }
}

/// Current `g_nguest_syms`, re-read on every use: the underscore pass
/// must observe appends made by its own earlier iterations (and by
/// `guest_sym_add` during the walk), exactly as the C loop condition
/// re-reads the global.
fn nguest_syms() -> c_int {
    unsafe { g_nguest_syms }
}

/// Copy of `g_guest_syms[idx]` plus its name bytes, for an in-range
/// index with `0 <= idx < MAX_GUEST_SYMS` (callers guarantee this;
/// a null name, impossible via `guest_sym_add`'s `strdup`, reads as
/// empty here where C would dereference null).
fn guest_sym_at(idx: c_int) -> Option<(Vec<u8>, u64)> {
    if idx < 0 {
        return None;
    }
    let idx = idx as usize;
    if idx >= MAX_GUEST_SYMS {
        return None;
    }
    // SAFETY: idx is within the fixed table; copy the entry out by
    // value before any call that could append to the table.
    let entry = unsafe {
        std::ptr::addr_of!(g_guest_syms)
            .cast::<GuestSym>()
            .add(idx)
            .read()
    };
    let name = if entry.name.is_null() {
        Vec::new()
    } else {
        // SAFETY: table entries hold NUL-terminated names (strdup).
        unsafe { CStr::from_ptr(entry.name) }.to_bytes().to_vec()
    };
    Some((name, entry.addr))
}

/// The C underscore-variant append, verbatim in effect:
/// `g_guest_syms[g_nguest_syms].name = alt; .addr = addr;
/// g_nguest_syms++;` — direct store, no hash insertion, no capture.
/// `idx` is the count read by the caller (the C index expression
/// evaluates `g_nguest_syms` at the store, with no intervening call).
fn store_guest_sym_direct(idx: c_int, name: *mut c_char, addr: u64) {
    // SAFETY: caller checked `0 <= idx < MAX_GUEST_SYMS` and that idx
    // is the live append position; `name` is a leaked CString (the
    // `strdup` ownership shape C uses for table entries).
    unsafe {
        std::ptr::addr_of_mut!(g_guest_syms)
            .cast::<GuestSym>()
            .add(idx as usize)
            .write(GuestSym { name, addr });
        g_nguest_syms = idx + 1;
    }
}

// ---------------------------------------------------------------------------
// trie_uleb (loader.c:281-285)
// ---------------------------------------------------------------------------

/// Bounded ULEB128 over `trie` starting at `start`; returns the value
/// and the index just past the last consumed byte.
///
/// Mirrors `trie_uleb(p, end, &v)`: stops at `trie.len()`, returns the
/// partial accumulation when input ends mid-ULEB or the shift would
/// exceed 63 (`sh > 63` break — the last contributing byte is shifted
/// by 63). `start > trie.len()` yields `(0, start)`, matching the C
/// `p < end` test failing for the `end + 1` pointer a truncated final
/// label produces (see the module TODO).
pub fn trie_uleb(trie: &[u8], start: usize) -> (u64, usize) {
    let mut r: u64 = 0;
    let mut sh: u32 = 0;
    let mut p = start;
    while p < trie.len() {
        let b = trie[p];
        p += 1;
        if sh < 64 {
            r |= u64::from(b & 0x7F) << sh;
        }
        if b & 0x80 == 0 {
            return (r, p);
        }
        sh += 7;
        if sh > 63 {
            break;
        }
    }
    (r, p)
}

// ---------------------------------------------------------------------------
// resolve_reexports (loader.c:287-299)
// ---------------------------------------------------------------------------

/// Port of `resolve_reexports` (`loader.c:287-299`): for each deferred
/// re-export, look the import name up in the guest-symbol registry —
/// verbatim, then with a `_` prepended (the `"_" + imp` string
/// truncated to 1023 bytes by the C `tmp[1024]` `snprintf`) if it
/// does not already start with `_`, else with the leading `_`
/// stripped — and register
/// the export name at the found address. Entries whose import name
/// cannot be found are skipped; `guest_sym_add`'s first-wins rule
/// makes repeat calls idempotent. The list itself is never cleared.
pub fn resolve_reexports() {
    // Snapshot under the lock, then release it before the extern
    // calls (C iterates the raw arrays; nothing there mutates the
    // list during resolution either).
    let pending = lock_reexports().clone();
    for entry in &pending {
        let imp = &entry.import_name;
        let mut addr = guest_sym_lookup_bytes(imp);
        if addr == 0 && imp.first() != Some(&b'_') {
            // C: snprintf(tmp[1024], "_%s", imp) — "_" + imp, cut to
            // 1023 bytes. An empty imp falls in this branch (imp[0]
            // is '\0' in C), looking up "_".
            let mut tmp = Vec::with_capacity(imp.len() + 1);
            tmp.push(b'_');
            tmp.extend_from_slice(imp);
            tmp.truncate(PREFIX_MAX - 1);
            addr = guest_sym_lookup_bytes(&tmp);
        }
        if addr == 0 && imp.first() == Some(&b'_') {
            addr = guest_sym_lookup_bytes(&imp[1..]);
        }
        if addr != 0 {
            guest_sym_add_bytes(&entry.export_name, addr);
        }
    }
}

// ---------------------------------------------------------------------------
// trie_walk (loader.c:300-335)
// ---------------------------------------------------------------------------

/// Port of `trie_walk(trie, sz, node_off, prefix, plen, image_actual)`
/// (`loader.c:300-335`).
///
/// `prefix` is the caller-owned 1024-byte path buffer; `plen` is the
/// current path length in it. Recursion guarantees `plen < 1024` (see
/// the module TODO for direct callers violating that). At a terminal
/// node the current path `prefix[..plen]` is registered — or deferred
/// onto [`REEXPORTS`] for a REEXPORT terminal. Child labels are
/// appended at `plen` and recursed into with their absolute offset;
/// a label reaching the 1024 bound returns from this node at once,
/// abandoning its remaining siblings, as in C.
pub fn trie_walk(
    trie: &[u8],
    node_off: usize,
    prefix: &mut [u8; PREFIX_MAX],
    plen: usize,
    image_actual: u64,
) {
    if node_off >= trie.len() {
        return;
    }
    if plen >= PREFIX_MAX {
        return;
    }
    let (term_size, term_start) = trie_uleb(trie, node_off);
    if term_size > 0 {
        let (flags, after_flags) = trie_uleb(trie, term_start);
        // C: prefix[plen] = 0; (kept to mirror the buffer state —
        // reads below use the tracked length).
        prefix[plen] = 0;
        if flags & EXPORT_FLAG_REEXPORT != 0 {
            // REEXPORT (checked first, even if 0x10 is also set):
            // ordinal ULEB (discarded), then the import name. Defer:
            // the target image may not be loaded yet.
            let (_ordinal, import_start) = trie_uleb(trie, after_flags);
            let import_start = import_start.min(trie.len());
            // C `strdup((const char *)q)` is unbounded by the trie
            // end; here the name stops at the end (module TODO).
            let import_end = trie[import_start..]
                .iter()
                .position(|&b| b == 0)
                .map_or(trie.len(), |i| import_start + i);
            push_reexport(
                prefix[..plen].to_vec(),
                trie[import_start..import_end].to_vec(),
            );
        } else if flags & EXPORT_FLAG_STUB_AND_RESOLVER != 0 {
            // STUB_AND_RESOLVER: stub and resolver ULEBs; the stub
            // offset is registered, the resolver is discarded.
            let (stub, after_stub) = trie_uleb(trie, after_flags);
            let (_resolver, _after_resolver) = trie_uleb(trie, after_stub);
            guest_sym_add_bytes(&prefix[..plen], image_actual.wrapping_add(stub));
        } else {
            let (addr, _after_addr) = trie_uleb(trie, after_flags);
            guest_sym_add_bytes(&prefix[..plen], image_actual.wrapping_add(addr));
        }
    }
    // Children follow the terminal payload. C computes
    // `cp = term_start + term_size` and returns if `cp >= end`.
    let mut cp = term_start.saturating_add(term_size as usize);
    if cp >= trie.len() {
        return;
    }
    let nchild = trie[cp];
    cp += 1;
    for _ in 0..nchild {
        let label_start = cp;
        let mut lp = cp;
        while lp < trie.len() && trie[lp] != 0 {
            lp += 1;
        }
        let llen = lp - label_start;
        if plen + llen >= PREFIX_MAX {
            return;
        }
        prefix[plen..plen + llen].copy_from_slice(&trie[label_start..lp]);
        // `lp + 1` may be `len + 1` for a label truncated by the trie
        // end: trie_uleb then yields child_off 0, as in C (module
        // TODO). Child offsets are absolute from the trie start.
        let (child_off, next_cp) = trie_uleb(trie, lp + 1);
        cp = next_cp;
        trie_walk(trie, child_off as usize, prefix, plen + llen, image_actual);
        if cp >= trie.len() {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// register_exports_current (loader.c:336-353)
// ---------------------------------------------------------------------------

/// Port of `register_exports_current` (`loader.c:336-353`); exported
/// as `tl.h:121` declares it.
///
/// Returns immediately when there is no exports trie
/// (`g_exports_off == 0 || g_exports_size == 0 || g_file == NULL`).
/// Otherwise walks the current image's exports trie into the global
/// guest-symbol registry, then registers an underscore-prefixed
/// variant of every symbol that walk added whose name does not
/// already start with `_` (exports-trie keys may or may not carry
/// the Mach-O leading underscore; both spellings must resolve).
/// With `TL_DEBUG_INITS` set, reports how many symbols this call
/// added in total, variants included.
#[no_mangle]
pub extern "C" fn register_exports_current() {
    // SAFETY (trie slice): the globals are read once, as C evaluates
    // them for the call; `trie_walk` receives `image_actual` by value
    // either way. Forming the slice relies on the loader invariant
    // (set by load_file/map_guest) that `g_file` buffers at least
    // `g_slice_off + g_exports_off + g_exports_size` bytes; C performs
    // no bounds check here (module TODO).
    let (file, slice_off, exports_off, exports_size, image_actual) = unsafe {
        (
            g_file,
            g_slice_off,
            g_exports_off,
            g_exports_size,
            g_image_actual,
        )
    };
    if exports_off == 0 || exports_size == 0 || file.is_null() {
        return;
    }
    let trie_start = slice_off.wrapping_add(u64::from(exports_off)) as usize;
    let trie = unsafe {
        std::slice::from_raw_parts(file.add(trie_start), exports_size as usize)
    };

    let mut prefix = [0u8; PREFIX_MAX];
    let before = nguest_syms();
    trie_walk(trie, 0, &mut prefix, 0, image_actual);

    // Underscore variants for the symbols this walk added. The loop
    // condition re-reads g_nguest_syms each iteration, as C does, so
    // variants appended here are visited (and skipped: leading '_').
    let mut i = before;
    while i < nguest_syms() {
        let Some((name, addr)) = guest_sym_at(i) else {
            // Out-of-table index (corrupt count): C would read out of
            // bounds; stop instead (module TODO).
            break;
        };
        if name.first() != Some(&b'_') {
            // C's dead `snprintf(tmp, "_")` is omitted (module TODO).
            let mut alt_bytes = Vec::with_capacity(name.len() + 1);
            alt_bytes.push(b'_');
            alt_bytes.extend_from_slice(&name);
            // No interior NUL: `name` came from a CStr.
            let alt = CString::new(alt_bytes).unwrap_or_default();
            // C order: `!guest_sym_lookup(alt) && g_nguest_syms <
            // MAX_GUEST_SYMS`, short-circuiting in that order — the
            // count is only read when the lookup missed.
            let absent = unsafe { guest_sym_lookup(alt.as_ptr()) } == 0;
            if absent {
                let count = nguest_syms();
                if count < MAX_GUEST_SYMS as c_int && count >= 0 {
                    // Leaked like C's strdup-owned alt; ownership
                    // passes to the table entry. On any other path
                    // `alt` is dropped here, matching C's `free(alt)`.
                    let raw = alt.into_raw();
                    store_guest_sym_direct(count, raw, addr);
                }
            }
        }
        i += 1;
    }

    if debug_inits() {
        let now = nguest_syms();
        eprintln!(
            "DEBUG exports registered: {} total guest syms={}",
            now - before,
            now
        );
    }
}
