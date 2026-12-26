//! Slice 88 — guest ObjC class/category registries and the
//! `__objc_classlist` / `__objc_catlist` section scans that fill them.
//!
//! C sources ported:
//! - `src/hostcall.c:351-368` — `GuestClassReg` + `g_gclasses[8192]` /
//!   `g_ngclasses` storage and `guest_class_register`: reject null /
//!   full, read the `ro` pointer at `klass+32`, the name pointer at
//!   `ro+24`, copy the name byte-by-byte (250-byte scan, empty and
//!   250+ rejected), dedup by `klass` only, `strdup` the name.
//! - `src/hostcall.c:369-379` — `GuestCategory { cls, inst_ml,
//!   class_ml }` + `g_gcats[4096]` / `g_ngcats` storage and
//!   `guest_category_register`: reject null / full / not-in-regions
//!   (40 bytes), read `cls` at `cat+8` (must be non-null and
//!   in-regions), `inst_ml` at `cat+16`, `class_ml` at `cat+24`,
//!   dedup by the exact three fields.
//! - `src/hostcall.c:380-383` — `guest_class_lookup`: first
//!   `strcmp` match wins, else 0.
//! - `src/loader.c:455-465` (inside `dep_phase2`, `loader.c:448-486`)
//!   and `src/main.c:118-128` (inside `run_mode`, `main.c:103-193`) —
//!   the identical per-section scan loops: for each section, if
//!   `sectname` is `__objc_catlist` register every non-zero `u64` in
//!   `sec->addr + g_slide` (`size/8` entries) as a category, and
//!   independently if `strncmp(sectname, "__objc_classlist", 16) == 0`
//!   register every non-zero entry as a class. The two copies are
//!   extracted here into one core scan ([`scan_objc_sections_of_current_image`])
//!   with two site-named wrappers (see below).
//! - Declarations from `src/tl.h:81-83` (the three registry
//!   functions), `tl.h:53-54` (`in_regions` / `rd_mem`), and
//!   `tl.h:109,114` (`g_slide`, `g_sections` / `g_nsections`).
//!   Guest layouts are never named structs in C — only the offset
//!   literals above — so they are reproduced as offset constants.
//!
//! Semantics preserved, including the easy-to-lose parts:
//! - Order is section order, then entry index order; within one
//!   section the catlist `if` runs before the classlist `if`, and
//!   they are independent `if`s exactly as in C (not `else if`).
//!   Both call sites run the loop only after binds and TLS scan:
//!   `dep_phase2` under its `ok` gate (`loader.c:452-467`, followed
//!   by `guest_patch_image_ivars`), `run_mode` unconditionally after
//!   the already-checked `apply_image_binds` (`main.c:116-129`,
//!   likewise followed by the ivar patch). That gating/patch belongs
//!   to the `dep_phase2` / `run_mode` slices; the wrappers here are
//!   the scan loop only, to be called at exactly those points.
//! - Class dedup is by `klass` alone, and runs *after* the ro/name
//!   reads: a duplicate `klass` keeps the first stored name even if
//!   the new ro has another; the same *name* under a different
//!   `klass` is kept too, and [`guest_class_lookup`] returns the
//!   first match. Category dedup is by the full
//!   `(cls, inst_ml, class_ml)` triple: same `cls` with a different
//!   method list is kept. Neither registry is ever cleared, shrunk,
//!   or snapshotted — `dep_phase2` registrations deliberately
//!   outlive the loader-global restore around them.
//! - Caps are checked first, in C order (class: before any guest
//!   read; category: before the `in_regions(cat, 40)` check), and
//!   overflow entries are silently dropped. Class names are
//!   rejected when empty or when no NUL appears in the first 250
//!   bytes (max accepted length 249); bytes after the first are
//!   read by unchecked `rd_mem` per byte exactly as in C — only the
//!   first byte is region-checked (`in_regions(np, 1)`), so a name
//!   running off its region hits `rd_mem`'s fault path as in C.
//!   No printability check is applied (unlike `guest_read_objc_str`
//!   elsewhere): arbitrary non-NUL bytes are copied and `strdup`d.
//! - The classlist test is the `strncmp(..., 16)` fix, preserved:
//!   `"__objc_classlist"` is exactly 16 bytes and fills `sectname`
//!   with no NUL, so a `strcmp` would run on into the adjacent
//!   `segname` field. Here it is plain 16-byte equality. The
//!   catlist test keeps C `strcmp` semantics (14 bytes + NUL at
//!   byte 14; byte 15 never consulted).
//! - Section arrays are read by direct dereference at
//!   `sec->addr + g_slide` (the mapped guest image), `size/8`
//!   entries, zero entries skipped by the scanner before the
//!   register call. Reads use `read_unaligned`, where C's typed
//!   pointer assumed alignment — same bytes on arm64.
//! - No locking, as in C: registration happens in the loader phase
//!   and the registries are read lock-free by the consumers
//!   (`guest_lookup_method2`, `guest_collect_methods`,
//!   `guest_patch_image_ivars` in `hostcall.c`). Names are
//!   `strdup`d and never freed, as in C (there is no removal path).
//!
//! TODOs (verify at integration; C behaviour preserved as written):
//! - Deduplicate `Section64` and the scan loop with slice 45
//!   (`45-loader-snapshot.rs`), which already inlines this loop in
//!   its `dep_phase2` and declares the register functions `extern`:
//!   on integration that inline loop should call
//!   [`dep_phase2_objc_scan`] instead, and the `extern` declarations
//!   should resolve to the `#[no_mangle]` definitions below. The
//!   consumer slices reading `g_gclasses` / `g_gcats` must likewise
//!   share these definitions and the `8192` / `4096` capacities.
//! - In C the two registry arrays are `static` (file-local to
//!   `hostcall.c`); here they are `#[no_mangle] pub static mut`
//!   under their C names so the other hostcall slices can reach
//!   the single shared instance. Confirm visibility policy when
//!   consolidating into one crate (crate-private may suffice).
//! - Defensive divergences that trigger only where C would crash
//!   or read out of bounds: counts are clamped to capacity
//!   (a negative count reads as 0 instead of indexing before the
//!   array), a null section pointer is skipped, and a null lookup
//!   name or null stored name yields no match instead of C
//!   `strcmp(NULL, …)` crashing. A failed `strdup` is stored as
//!   null exactly as C stores it; the lookup skip above is the
//!   only deviation on that path.
//! - Thread safety is exactly C's (none): the runtime `dlopen`
//!   path reaches registration via `dep_phase2` while other threads
//!   may read the registries, as in C. Adding a lock is an
//!   integration decision, not a silent port change.

use std::ffi::{c_char, c_int, CStr};
use std::ptr;

// ---------------------------------------------------------------------------
// Guest ObjC layouts (offsets are the literal constants used in C)
// ---------------------------------------------------------------------------

/// `objc_class` field holding the `ro` pointer (`rd_mem(klass+32, 8)`).
pub const CLASS_DATA_OFF: u64 = 32;
/// `class_ro_t` field holding the class name pointer; the C
/// `in_regions(ro, 32)` check covers this field.
pub const RO_NAME_OFF: u64 = 24;
/// Region size required at `ro` before reading its name field.
pub const RO_MIN_SIZE: u64 = 32;
/// Bytes required at the name pointer (`in_regions(np, 1)`: first
/// byte only — see the module docs on unchecked continuation).
pub const NAME_FIRST_BYTE: u64 = 1;

/// Guest `category_t` fields read by `guest_category_register`:
/// `cls` is at +8 (`objc_class *`), the instance method list at
/// +16 and the class method list at +24 (+0 is the category name,
/// +32 the protocols; none of those is read here).
pub const CAT_CLS_OFF: u64 = 8;
pub const CAT_INST_ML_OFF: u64 = 16;
pub const CAT_CLASS_ML_OFF: u64 = 24;
/// Region size required at the category pointer (`in_regions(cat, 40)`).
pub const CAT_MIN_SIZE: u64 = 40;

/// Fixed registry capacities (`g_gclasses[8192]`, `g_gcats[4096]`).
pub const MAX_GUEST_CLASSES: usize = 8192;
pub const MAX_GUEST_CATEGORIES: usize = 4096;
/// Loader section table capacity (`g_sections[1024]`, `tl.h:114`).
pub const MAX_SECTIONS: usize = 1024;

/// C name buffer `char buf[256]` and its scan bound: the loop copies
/// at most 250 bytes and rejects when `i == 0 || i >= 250`, so names
/// of 249 bytes + NUL are the longest accepted.
pub const CLASS_NAME_BUF: usize = 256;
pub const CLASS_NAME_SCAN_LIMIT: usize = 250;

/// `struct section_64` (80 bytes), defined locally for the scan
/// loops; `sectname`/`segname` are fixed 16-byte NUL-padded fields.
/// Only `sectname`, `addr` and `size` are read by this slice.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Section64 {
    pub sectname: [u8; 16],
    pub segname: [u8; 16],
    pub addr: u64,
    pub size: u64,
    pub offset: u32,
    pub align: u32,
    pub reloff: u32,
    pub nreloc: u32,
    pub flags: u32,
    pub reserved1: u32,
    pub reserved2: u32,
    pub reserved3: u32,
}

const _: () = assert!(std::mem::size_of::<Section64>() == 80);

// ---------------------------------------------------------------------------
// Registry entries and storage (hostcall.c:352-353, 369-370)
// ---------------------------------------------------------------------------

/// `GuestClassReg` (`hostcall.c:352`): `{ char *name; uint64_t klass; }`.
/// `name` is a leaked `strdup` in C and stays one here. Kept
/// `#[repr(C)]` so the remaining C-shaped consumers
/// (`guest_patch_image_ivars`, method lookup) keep working during
/// integration.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GuestClassReg {
    pub name: *mut c_char,
    pub klass: u64,
}

impl GuestClassReg {
    /// Zero entry: null name, null class.
    pub const EMPTY: Self = Self {
        name: ptr::null_mut(),
        klass: 0,
    };
}

/// `GuestCategory` (`hostcall.c:369`):
/// `{ uint64_t cls, inst_ml, class_ml; }` — the target class and its
/// instance/class method lists, copied from the guest category at
/// offsets 8/16/24.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GuestCategory {
    pub cls: u64,
    pub inst_ml: u64,
    pub class_ml: u64,
}

const _: () = assert!(std::mem::size_of::<GuestClassReg>() == 16);
const _: () = assert!(std::mem::size_of::<GuestCategory>() == 24);

/// Registry storage, defined here (see the module TODO on the C
/// `static` becoming `#[no_mangle]`). Entries `[0..g_ngclasses]`
/// are live; the rest is stale/zero and never read.
#[no_mangle]
pub static mut g_gclasses: [GuestClassReg; MAX_GUEST_CLASSES] =
    [GuestClassReg::EMPTY; MAX_GUEST_CLASSES];
/// Live class count (`hostcall.c:353`).
#[no_mangle]
pub static mut g_ngclasses: c_int = 0;
/// Category registry storage (`hostcall.c:370`).
#[no_mangle]
pub static mut g_gcats: [GuestCategory; MAX_GUEST_CATEGORIES] =
    [const { GuestCategory { cls: 0, inst_ml: 0, class_ml: 0 } }; MAX_GUEST_CATEGORIES];
/// Live category count (`hostcall.c:370`).
#[no_mangle]
pub static mut g_ngcats: c_int = 0;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    // memory.c via tl.h:53-54.
    pub fn in_regions(a: u64, sz: u64) -> bool;
    pub fn rd_mem(addr: u64, size: c_int) -> u64;
    // libc: C stores `strdup(buf)` and never frees it.
    pub fn strdup(s: *const c_char) -> *mut c_char;

    // Loader globals owned by loader.c / tl.h:109,114.
    pub static mut g_sections: [*mut Section64; MAX_SECTIONS];
    pub static mut g_nsections: c_int;
    pub static mut g_slide: u64;
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Live class count for C-style `i < g_ngclasses` loops, clamped to
/// the array (see the module TODO on negative/over-capacity counts,
/// which monotonic `guest_class_register` calls cannot produce).
fn live_class_count() -> usize {
    let n = unsafe { g_ngclasses };
    if n <= 0 {
        0
    } else if (n as usize) > MAX_GUEST_CLASSES {
        MAX_GUEST_CLASSES
    } else {
        n as usize
    }
}

/// Live category count, clamped likewise.
fn live_category_count() -> usize {
    let n = unsafe { g_ngcats };
    if n <= 0 {
        0
    } else if (n as usize) > MAX_GUEST_CATEGORIES {
        MAX_GUEST_CATEGORIES
    } else {
        n as usize
    }
}

/// Copy of entry `i` (caller guarantees `i < live_class_count()`).
fn class_at(i: usize) -> GuestClassReg {
    // SAFETY: in-bounds live entry, as bounded by the caller.
    unsafe { g_gclasses[i] }
}

/// Copy of category `i` (caller guarantees
/// `i < live_category_count()`).
fn category_at(i: usize) -> GuestCategory {
    // SAFETY: in-bounds live entry, as bounded by the caller.
    unsafe { g_gcats[i] }
}

/// The `buf[256]` / 250-byte name copy from `guest_class_register`
/// (`hostcall.c:358-363`): bytes are fetched one at a time via
/// `rd_mem`, stopping at the first NUL (which is stored). Returns
/// the buffer iff the C code would accept it — NUL found within
/// the scan and non-empty — i.e. iff `i != 0 && i < 250` at loop
/// exit, where `i` is the NUL's index on a break.
fn read_class_name_buf(np: u64) -> Option<[u8; CLASS_NAME_BUF]> {
    let mut buf = [0u8; CLASS_NAME_BUF];
    let mut i = 0usize;
    while i < CLASS_NAME_SCAN_LIMIT {
        let c = unsafe { rd_mem(np.wrapping_add(i as u64), 1) } as u8;
        buf[i] = c;
        if c == 0 {
            break;
        }
        i += 1;
    }
    buf[CLASS_NAME_BUF - 1] = 0;
    if i == 0 || i >= CLASS_NAME_SCAN_LIMIT {
        None
    } else {
        Some(buf)
    }
}

// ---------------------------------------------------------------------------
// guest_class_register / guest_category_register / guest_class_lookup
// ---------------------------------------------------------------------------

/// Port of `guest_class_register(uint64_t klass)` (`hostcall.c:354-368`).
///
/// No-op when `klass` is null or the registry is full (both checked
/// before any guest read); when the `ro` pointer at `klass+32` is
/// null or not fully in-regions (32 bytes); when the name pointer
/// at `ro+24` is null or its first byte is not in-regions; when the
/// name is empty or has no NUL in its first 250 bytes; or when
/// `klass` is already registered. Otherwise appends
/// `{ strdup(name), klass }`.
#[no_mangle]
pub extern "C" fn guest_class_register(klass: u64) {
    if klass == 0 || live_class_count() >= MAX_GUEST_CLASSES {
        return;
    }
    let ro = unsafe { rd_mem(klass.wrapping_add(CLASS_DATA_OFF), 8) };
    if ro == 0 || !unsafe { in_regions(ro, RO_MIN_SIZE) } {
        return;
    }
    let np = unsafe { rd_mem(ro.wrapping_add(RO_NAME_OFF), 8) };
    if np == 0 || !unsafe { in_regions(np, NAME_FIRST_BYTE) } {
        return;
    }
    let Some(buf) = read_class_name_buf(np) else {
        return;
    };
    // Dedup by klass only — checked after the name read, as in C.
    for j in 0..live_class_count() {
        if class_at(j).klass == klass {
            return;
        }
    }
    // C: `name = strdup(buf); klass = klass; g_ngclasses++`.
    // `buf` is NUL-terminated within its 256 bytes on this path.
    let name = unsafe { strdup(buf.as_ptr().cast::<c_char>()) };
    // SAFETY: `idx` is re-read from the live count; the cap check
    // above (and no guest re-entry via `strdup`) keeps it in bounds.
    unsafe {
        let idx = live_class_count();
        if idx >= MAX_GUEST_CLASSES {
            return;
        }
        g_gclasses[idx].name = name;
        g_gclasses[idx].klass = klass;
        g_ngclasses = idx as c_int + 1;
    }
}

/// Port of `guest_category_register(uint64_t cat)` (`hostcall.c:371-379`).
///
/// No-op when `cat` is null, the registry is full, or `cat` is not
/// fully in-regions (40 bytes) — checked in that order; when the
/// `cls` field at `cat+8` is null or not in-regions (8 bytes); or
/// when the exact `(cls, inst_ml, class_ml)` triple is already
/// registered. The two method-list pointers are stored unchecked
/// (either may be null).
#[no_mangle]
pub extern "C" fn guest_category_register(cat: u64) {
    if cat == 0 || live_category_count() >= MAX_GUEST_CATEGORIES {
        return;
    }
    if !unsafe { in_regions(cat, CAT_MIN_SIZE) } {
        return;
    }
    let cls = unsafe { rd_mem(cat.wrapping_add(CAT_CLS_OFF), 8) };
    if cls == 0 || !unsafe { in_regions(cls, 8) } {
        return;
    }
    let inst_ml = unsafe { rd_mem(cat.wrapping_add(CAT_INST_ML_OFF), 8) };
    let class_ml = unsafe { rd_mem(cat.wrapping_add(CAT_CLASS_ML_OFF), 8) };
    for i in 0..live_category_count() {
        let e = category_at(i);
        if e.cls == cls && e.inst_ml == inst_ml && e.class_ml == class_ml {
            return;
        }
    }
    // SAFETY: `idx` is re-read from the live count and cap-checked
    // before the store; nothing between the cap check above and
    // here re-enters guest code.
    unsafe {
        let idx = live_category_count();
        if idx >= MAX_GUEST_CATEGORIES {
            return;
        }
        g_gcats[idx].cls = cls;
        g_gcats[idx].inst_ml = inst_ml;
        g_gcats[idx].class_ml = class_ml;
        g_ngcats = idx as c_int + 1;
    }
}

/// First registered class whose stored name equals `want`
/// (backing `guest_class_lookup`).
fn lookup_class_cstr(want: &CStr) -> u64 {
    for i in 0..live_class_count() {
        let e = class_at(i);
        if e.name.is_null() {
            continue; // defensive; see module TODOs
        }
        // SAFETY: stored names are `strdup`d C strings, never freed
        // or mutated after registration.
        if unsafe { CStr::from_ptr(e.name) } == want {
            return e.klass;
        }
    }
    0
}

/// Port of `guest_class_lookup(const char *name)` (`hostcall.c:380-383`,
/// declared `tl.h:83`): linear scan, first `strcmp`-equal name wins,
/// 0 when there is no match. `CStr` equality is byte equality up to
/// the NUL, identical to the C `strcmp(entry, name) == 0` for valid
/// C strings — including non-UTF-8 names, which registration keeps.
#[no_mangle]
pub extern "C" fn guest_class_lookup(name: *const c_char) -> u64 {
    if name.is_null() {
        return 0; // defensive; see module TODOs
    }
    // SAFETY: the caller passes a valid NUL-terminated string, as
    // the C signature requires (the sole C caller passes a stack
    // buffer).
    lookup_class_cstr(unsafe { CStr::from_ptr(name) })
}

// ---------------------------------------------------------------------------
// Section scans (loader.c dep_phase2 / main.c run_mode)
// ---------------------------------------------------------------------------

/// Number of live sections for C-style `si < g_nsections` loops:
/// re-read from the global each iteration (registration cannot swap
/// it, but the check mirrors C's), clamped to the table capacity.
fn current_nsections() -> usize {
    let n = unsafe { g_nsections };
    if n <= 0 {
        0
    } else if (n as usize) > MAX_SECTIONS {
        MAX_SECTIONS
    } else {
        n as usize
    }
}

/// C `strcmp(field, name) == 0` for a 16-byte Mach-O name field
/// against the NUL-terminated literal `name` (given without its
/// terminator): bytes must match up to index `name.len()`, where
/// both sides must be NUL. For the 14-byte `"__objc_catlist"` the
/// comparison is decided at byte 14 and byte 15 is never read,
/// exactly as C's `strcmp` stops at the shared NUL.
fn sectname_strcmp_eq(field: &[u8; 16], name: &[u8]) -> bool {
    for i in 0..16 {
        let lit = if i < name.len() { name[i] } else { 0 };
        if field[i] != lit {
            return false;
        }
        if lit == 0 {
            return true;
        }
    }
    // No NUL in the field and every byte matched: only possible if
    // `name` filled all 16 bytes, where C's strcmp would run on
    // into `segname`. The sole caller passes a 14-byte literal, so
    // this is unreachable in practice.
    name.len() >= 16
}

/// `strcmp(sec->sectname, "__objc_catlist") == 0`.
fn sectname_is_catlist(field: &[u8; 16]) -> bool {
    sectname_strcmp_eq(field, b"__objc_catlist")
}

/// `strncmp(sec->sectname, "__objc_classlist", 16) == 0`: plain
/// 16-byte equality with no terminator — the fix that keeps the
/// comparison inside the `sectname` field when the name fills it.
fn sectname_is_classlist(field: &[u8; 16]) -> bool {
    *field == *b"__objc_classlist"
}

/// Shared body of the two C scan loops: walk the current image's
/// sections in order; per section, register every non-zero
/// `__objc_catlist` entry as a category, then independently every
/// non-zero `__objc_classlist` entry as a class. Entries are the
/// `u64`s at `sec->addr + g_slide`, `sec->size / 8` of them.
///
/// Fields are copied out of `g_sections[si]` before the register
/// calls, so a (hypothetical) globals swap by a callee cannot
/// change which section is being scanned mid-entry.
pub fn scan_objc_sections_of_current_image() {
    let mut si = 0usize;
    while si < current_nsections() {
        // SAFETY: `g_sections[si]` for `si < g_nsections` is a live
        // section record in the loader's table; its fields are
        // copied out before any call. A null pointer (impossible
        // under the loader invariants) is skipped defensively
        // where C would dereference it.
        let sec = unsafe { g_sections[si] };
        if !sec.is_null() {
            let (sectname, addr, size) =
                unsafe { ((*sec).sectname, (*sec).addr, (*sec).size) };
            let slide = unsafe { g_slide };

            if sectname_is_catlist(&sectname) {
                // SAFETY: guest array at `addr + slide` in the
                // mapped image, read exactly as C dereferences
                // `arr[i]`; `read_unaligned` only relaxes the
                // alignment assumption.
                let arr = addr.wrapping_add(slide) as *const u64;
                for i in 0..(size / 8) as usize {
                    let v = unsafe { arr.add(i).read_unaligned() };
                    if v != 0 {
                        guest_category_register(v);
                    }
                }
            }
            if sectname_is_classlist(&sectname) {
                // SAFETY: as the catlist scan above.
                let arr = addr.wrapping_add(slide) as *const u64;
                for i in 0..(size / 8) as usize {
                    let v = unsafe { arr.add(i).read_unaligned() };
                    if v != 0 {
                        guest_class_register(v);
                    }
                }
            }
        }
        si += 1;
    }
}

/// The scan at `loader.c:455-465`, to be called from `dep_phase2`
/// with the dependency's globals active, after its binds and TLS
/// scan succeed, and before `guest_patch_image_ivars`
/// (`loader.c:466`) — the `ok` gating stays with `dep_phase2`.
pub fn dep_phase2_objc_scan() {
    scan_objc_sections_of_current_image();
}

/// The scan at `main.c:118-128`, to be called from `run_mode` after
/// `apply_image_binds` / `scan_tlv_image` succeed and before
/// `guest_patch_image_ivars` (`main.c:129`).
pub fn run_mode_objc_scan() {
    scan_objc_sections_of_current_image();
}
