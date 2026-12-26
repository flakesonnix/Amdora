//! Slice 45 — `loader.c`: guest-image loader-state snapshots and the two
//! phases of loading a dependent guest image.
//!
//! C sources ported:
//! - `src/loader.c:395-405` — `LoaderSnap`: the whole per-image loader
//!   state, reproduced field-for-field (same order, same array capacities).
//! - `src/loader.c:406-419` — `snap_save`: copy the current loader globals
//!   into a snapshot.
//! - `src/loader.c:420-432` — `snap_restore`: copy a snapshot back into
//!   the loader globals.
//! - `src/loader.c:433-447` — `dep_phase1`: save the caller's state,
//!   `load_file` + `map_guest` a dependency, register its exports, save
//!   the dependency's state post-map, then restore the caller's globals.
//! - `src/loader.c:448-486` — `dep_phase2`: save the caller's state,
//!   restore the dependency's, apply its binds, scan its TLS and ObjC
//!   sections, capture its initializers (post-bind, while its globals are
//!   active), then restore the caller's globals.
//! - `src/tl.h:93-117` — declarations of the loader/handles globals that
//!   the snapshot copies (storage is still C: `loader.c` for the `g_*`
//!   loader state, `hostcall.c` for `g_libs`/`g_libhandles` and
//!   `g_dep_images_count`); `src/tl.h:81-86,118-127` for the functions
//!   called. Mach-O layouts/constants are from `<mach-o/loader.h>`
//!   (`SECTION_TYPE` 0xff, `S_MOD_INIT_FUNC_POINTERS` 0x9,
//!   `S_INIT_FUNC_OFFSETS` 0x16), reproduced locally below.
//!
//! Semantics that are easy to lose and are preserved here:
//! - Snapshots swap *globals only*. They are shallow: `file`, `segs[]`,
//!   `sections[]`, `libs[]`, `rpaths[]` etc. are copied pointers, never
//!   duplicated or freed, and nothing is unmapped on restore. A mapped
//!   dependency image and its file buffer therefore persist for the life
//!   of the process (the C runtime path at `loader.c:623` leaks the
//!   snapshots for exactly this reason).
//! - Exports persist. `register_exports_current` in phase 1 deposits the
//!   dependency's symbols into the global guest-symbol registry
//!   (`g_guest_syms`/`g_nguest_syms`, plus deferred re-exports), none of
//!   which is in `LoaderSnap`; the unconditional `snap_restore` that
//!   follows does not unregister them. The same goes for the registries
//!   phase 2 fills while the dependency is active (TLS descriptors via
//!   `scan_tlv_image`, ObjC classes/categories, patched ivars) and for
//!   `g_dep_images_count`, which phase 1 increments: none is snapshotted.
//! - Initializers are captured in phase 2, after binds, with the
//!   dependency's globals active, and stored into the snapshot object
//!   itself (`ds->inits`/`ds->ninits`) — the one part of a snapshot that
//!   `snap_restore` never touches. `snap_save` zeroes `ninits` but
//!   leaves `inits[]` alone; callers read only `inits[..ninits]` after
//!   phase 2 (in reverse load order) to build the run list.
//! - Array copies are whole-array (`sizeof(g_segs)` etc. in C), including
//!   slots beyond the live count; the counts travel separately. A
//!   restore therefore also truncates appends made meanwhile (e.g. a
//!   dependency's `g_libs` entries vanish from the caller's list until
//!   the caller re-reads them from the dependency's own snapshot).
//!
//! TODOs (verify at integration; C behaviour is preserved as written):
//! - Ownership: C `dep_phase1` returns a `malloc`'d `LoaderSnap*` that
//!   callers `free()` (or deliberately leak, runtime path). Here it
//!   returns `Option<Box<LoaderSnap>>`; the integrating slice must drop
//!   the box after phase 2 on the static path and leak/forget it on the
//!   runtime path — or switch to `into_raw` + C `free` pairing if C
//!   callers remain. `Box` allocation failure aborts where C would
//!   dereference a null `malloc` result in `snap_save`.
//! - The loader globals remain C-owned and are accessed through the
//!   `extern "C"` statics below on every use (never cached across a call
//!   into C, which may itself swap them). `dep_phase2`'s `&mut LoaderSnap`
//!   makes C's would-be null-`ds` dereference unrepresentable.
//! - Local `MachHeader64`/`SegmentCommand64`/`Section64`/`LoaderSnap`
//!   definitions must be deduplicated with the other loader slices and
//!   their layouts re-verified (sizes are asserted below).
//! - Counts (`nsegs`, `nsections`, `ninits`, …) are copied verbatim,
//!   including nonsense values as C would. Loops mirror C's
//!   `si < g_nsections` tests (re-read each iteration, non-positive stops
//!   the loop) but index the fixed arrays with bounds checks, where C
//!   would read out of bounds if a count exceeded capacity.
//! - `inits[]` is zero-initialised here; in C `snap_save` leaves it
//!   indeterminate and only `ninits == 0` keeps it unread. Behaviour is
//!   identical for any in-bounds read.
//! - `sectname` comparison: `strcmp(secname, "__objc_catlist")` in C
//!   reads the 16-byte field as a C string. [`sectname_eq`] reproduces
//!   that up to the first NUL; a fully non-terminated 16-byte name would
//!   make C continue into `segname` (adjacent in `section_64`) — for the
//!   14-byte literal used here the comparison is decided by byte 14 and
//!   never reaches that case. `__objc_classlist` is exactly 16 bytes, so
//!   the C `strncmp(..., 16)` needs no terminator and is a plain
//!   16-byte equality.
//! - Guest section arrays are read through raw pointers at
//!   `sec->addr + g_slide` exactly as C dereferences them (no `rd_mem`
//!   checks, no fault handling added); this relies on the image being
//!   mapped into host memory as `map_guest` left it. Unaligned reads are
//!   used where C's typed-pointer dereference assumed alignment.
//! - Debug output goes through `eprintln!` instead of
//!   `fprintf(stderr, …)` (same text, `TL_DEBUG_INITS` re-tested with
//!   `getenv` at each original site; buffering/locking may differ).

use std::ffi::{c_char, c_int, c_void, CStr};

// ---------------------------------------------------------------------------
// Mach-O types (needed for the snapshot fields; layouts from loader.h)
// ---------------------------------------------------------------------------

/// `struct mach_header_64` (32 bytes). Only the pointer is stored by this
/// slice; fields are given in full for the integrating loader slices.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MachHeader64 {
    pub magic: u32,
    pub cputype: c_int,
    pub cpusubtype: c_int,
    pub filetype: u32,
    pub ncmds: u32,
    pub sizeofcmds: u32,
    pub flags: u32,
    pub reserved: u32,
}

/// `struct segment_command_64` (72 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SegmentCommand64 {
    pub cmd: u32,
    pub cmdsize: u32,
    pub segname: [u8; 16],
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub maxprot: c_int,
    pub initprot: c_int,
    pub nsects: u32,
    pub flags: u32,
}

/// `struct section_64` (80 bytes). `sectname`/`segname` are fixed
/// 16-byte, NUL-padded fields, not C strings with a guaranteed terminator.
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

const _: () = assert!(std::mem::size_of::<MachHeader64>() == 32);
const _: () = assert!(std::mem::size_of::<SegmentCommand64>() == 72);
const _: () = assert!(std::mem::size_of::<Section64>() == 80);

/// `SECTIONS`/`SECTION_TYPE` mask from `<mach-o/loader.h>`.
pub const SECTION_TYPE_MASK: u32 = 0xFF;
/// `S_MOD_INIT_FUNC_POINTERS`: section of relocated initializer pointers.
pub const S_MOD_INIT_FUNC_POINTERS: u32 = 0x9;
/// `S_INIT_FUNC_OFFSETS`: section of 32-bit initializer offsets.
pub const S_INIT_FUNC_OFFSETS: u32 = 0x16;

/// Fixed capacities, matching the C array declarations (`loader.c:8,15,17,18`;
/// `tl.h:93-94`; `LoaderSnap` at `loader.c:395-405`).
pub const MAX_SEGS: usize = 64;
pub const MAX_SECTIONS: usize = 1024;
pub const MAX_LIBS: usize = 32;
pub const MAX_RPATHS: usize = 16;
/// Initializers stored per snapshot (`ds->inits[256]`); distinct from the
/// 512-slot `g_dep_inits` run list the caller assembles from snapshots.
pub const MAX_SNAP_INITS: usize = 256;

// ---------------------------------------------------------------------------
// Snapshot type (loader.c:395-405, same fields in the same order)
// ---------------------------------------------------------------------------

/// `LoaderSnap`: a verbatim copy of the loader globals for one guest
/// image, plus the initializer list captured for it by [`dep_phase2`].
///
/// `#[repr(C)]` keeps the C field order/layout. All pointer/array fields
/// are shallow copies of the live globals. `inits`/`ninits` are *output*
/// storage owned by the snapshot: [`snap_save`] resets `ninits` to 0
/// (and leaves `inits` untouched); [`snap_restore`] never reads or writes
/// either, so a dependency's captured initializers survive the restore
/// of the caller's globals that follows their capture.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LoaderSnap {
    pub file: *mut u8,
    pub filesize: usize,
    pub slice_off: u64,
    pub hdr: *const MachHeader64,
    pub segs: [*mut SegmentCommand64; MAX_SEGS],
    pub nsegs: c_int,
    pub sections: [*mut Section64; MAX_SECTIONS],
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
    pub libs: [*mut c_char; MAX_LIBS],
    pub libhandles: [*mut c_void; MAX_LIBS],
    pub nlibs: c_int,
    pub rpaths: [*mut c_char; MAX_RPATHS],
    pub nrpaths: c_int,
    pub inits: [u64; MAX_SNAP_INITS],
    pub ninits: c_int,
}

impl Default for LoaderSnap {
    fn default() -> Self {
        Self {
            file: std::ptr::null_mut(), filesize: 0, slice_off: 0,
            hdr: std::ptr::null(), segs: [std::ptr::null_mut(); MAX_SEGS], nsegs: 0,
            sections: [std::ptr::null_mut(); MAX_SECTIONS], nsections: 0,
            entry_pref: 0, image_pref_base: 0, slide: 0, image_actual: 0,
            routines_init_pref: 0, chained_off: 0, chained_size: 0,
            bind_off: 0, bind_size: 0, weak_off: 0, weak_size: 0,
            lazy_off: 0, lazy_size: 0, rebase_off: 0, rebase_size: 0,
            symoff: 0, nsyms: 0, stroff: 0, strsize: 0,
            indirect_off: 0, nindirect: 0, exports_off: 0, exports_size: 0,
            libs: [std::ptr::null_mut(); MAX_LIBS],
            libhandles: [std::ptr::null_mut(); MAX_LIBS], nlibs: 0,
            rpaths: [std::ptr::null_mut(); MAX_RPATHS], nrpaths: 0,
            inits: [0; MAX_SNAP_INITS], ninits: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    // Loader globals owned by loader.c (tl.h:105-117).
    pub static mut g_file: *mut u8;
    pub static mut g_filesize: usize;
    pub static mut g_slice_off: u64;
    pub static mut g_hdr: *const MachHeader64;
    pub static mut g_segs: [*mut SegmentCommand64; MAX_SEGS];
    pub static mut g_nsegs: c_int;
    pub static mut g_sections: [*mut Section64; MAX_SECTIONS];
    pub static mut g_nsections: c_int;
    pub static mut g_entry_pref: u64;
    pub static mut g_image_pref_base: u64;
    pub static mut g_slide: u64;
    pub static mut g_image_actual: u64;
    pub static mut g_routines_init_pref: u64;
    pub static mut g_chained_off: u32;
    pub static mut g_chained_size: u32;
    pub static mut g_bind_off: u32;
    pub static mut g_bind_size: u32;
    pub static mut g_weak_off: u32;
    pub static mut g_weak_size: u32;
    pub static mut g_lazy_off: u32;
    pub static mut g_lazy_size: u32;
    pub static mut g_rebase_off: u32;
    pub static mut g_rebase_size: u32;
    pub static mut g_symoff: u32;
    pub static mut g_nsyms: u32;
    pub static mut g_stroff: u32;
    pub static mut g_strsize: u32;
    pub static mut g_indirect_off: u32;
    pub static mut g_nindirect: u32;
    pub static mut g_exports_off: u32;
    pub static mut g_exports_size: u32;
    pub static mut g_rpaths: [*mut c_char; MAX_RPATHS];
    pub static mut g_nrpaths: c_int;
    // Globals owned by hostcall.c (tl.h:93-97).
    pub static mut g_libs: [*mut c_char; MAX_LIBS];
    pub static mut g_libhandles: [*mut c_void; MAX_LIBS];
    pub static mut g_nlibs: c_int;
    pub static mut g_dep_images_count: c_int;

    // loader.c: load_file (27), map_guest (253), register_exports_current
    // (336), apply_image_binds (383), scan_tlv_image (354).
    pub fn load_file(path: *const c_char) -> bool;
    pub fn map_guest() -> bool;
    pub fn register_exports_current();
    pub fn apply_image_binds() -> c_int;
    pub fn scan_tlv_image();
    // hostcall.c (tl.h:81-82,86): registries filled while a dependency is
    // the active image; their contents are not part of any snapshot.
    pub fn guest_category_register(cat: u64);
    pub fn guest_class_register(klass: u64);
    pub fn guest_patch_image_ivars();

    pub fn getenv(name: *const c_char) -> *mut c_char;
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `getenv("TL_DEBUG_INITS") != NULL`, re-evaluated at each C debug site.
fn debug_inits() -> bool {
    unsafe { !getenv(b"TL_DEBUG_INITS\0".as_ptr().cast::<c_char>()).is_null() }
}

/// Number of live sections for C-style `si < g_nsections` loops: re-read
/// from the global (callers/callees may swap it), non-positive counts
/// stop the loop exactly as in C.
fn current_nsections() -> usize {
    let n = unsafe { g_nsections };
    if n <= 0 { 0 } else { n as usize }
}

/// C `strcmp(field, name) == 0` for a 16-byte Mach-O name field against
/// the NUL-terminated literal `name` (given without its terminator):
/// bytes must match up to the field's first NUL, which must coincide
/// with the literal's end. See the module TODO on non-terminated fields.
fn sectname_eq(field: &[u8; 16], name: &[u8]) -> bool {
    for (i, &b) in field.iter().enumerate() {
        let lit = if i < name.len() { name[i] } else { 0 };
        if b != lit {
            return false;
        }
        if b == 0 {
            return true;
        }
    }
    // No NUL in the field and every byte matched: only possible when
    // `name` fills all 16 bytes, where C's strcmp would run on into
    // `segname`. The sole caller passes a 14-byte literal, decided at
    // byte 14 above, so this is unreachable in practice.
    name.len() >= 16
}

/// Append one initializer, C-style: `if (ds->ninits < 256) ds->inits[ds->ninits++] = v;`
/// (the `ninits >= 0` guard only excludes states C could not produce).
fn push_init(ds: &mut LoaderSnap, v: u64) {
    if ds.ninits >= 0 && (ds.ninits as usize) < MAX_SNAP_INITS {
        ds.inits[ds.ninits as usize] = v;
        ds.ninits += 1;
    }
}

// ---------------------------------------------------------------------------
// snap_save / snap_restore (loader.c:406-432)
// ---------------------------------------------------------------------------

/// Port of `snap_save(LoaderSnap *s)` (`loader.c:406-419`): copy every
/// loader global into `s` — whole arrays regardless of the counts, the
/// counts themselves verbatim, and all scalars — then set `s->ninits = 0`.
/// `s->inits` is deliberately not cleared (see [`LoaderSnap`]).
pub fn snap_save(s: &mut LoaderSnap) {
    // SAFETY: the globals are plain loader state owned by this module's
    // C counterparts; copying them is the whole purpose of the call, and
    // no C code runs concurrently on them in the loader's single-threaded
    // use, exactly as the C original assumes.
    unsafe {
        s.file = g_file;
        s.filesize = g_filesize;
        s.slice_off = g_slice_off;
        s.hdr = g_hdr;
        s.segs = g_segs;
        s.nsegs = g_nsegs;
        s.sections = g_sections;
        s.nsections = g_nsections;
        s.entry_pref = g_entry_pref;
        s.image_pref_base = g_image_pref_base;
        s.slide = g_slide;
        s.image_actual = g_image_actual;
        s.routines_init_pref = g_routines_init_pref;
        s.chained_off = g_chained_off;
        s.chained_size = g_chained_size;
        s.bind_off = g_bind_off;
        s.bind_size = g_bind_size;
        s.weak_off = g_weak_off;
        s.weak_size = g_weak_size;
        s.lazy_off = g_lazy_off;
        s.lazy_size = g_lazy_size;
        s.rebase_off = g_rebase_off;
        s.rebase_size = g_rebase_size;
        s.symoff = g_symoff;
        s.nsyms = g_nsyms;
        s.stroff = g_stroff;
        s.strsize = g_strsize;
        s.indirect_off = g_indirect_off;
        s.nindirect = g_nindirect;
        s.exports_off = g_exports_off;
        s.exports_size = g_exports_size;
        s.libs = g_libs;
        s.libhandles = g_libhandles;
        s.nlibs = g_nlibs;
        s.rpaths = g_rpaths;
        s.nrpaths = g_nrpaths;
    }
    s.ninits = 0;
}

/// Port of `snap_restore(LoaderSnap *s)` (`loader.c:420-432`): copy a
/// snapshot back into the loader globals, whole arrays and counts
/// included. `s` is only read — in particular its `inits`/`ninits` are
/// untouched, and nothing snapshotted is freed or unmapped.
pub fn snap_restore(s: &LoaderSnap) {
    // SAFETY: mirror of [`snap_save`]; writing the globals back to the
    // values recorded for another image is the intended state swap.
    unsafe {
        g_file = s.file;
        g_filesize = s.filesize;
        g_slice_off = s.slice_off;
        g_hdr = s.hdr;
        g_segs = s.segs;
        g_nsegs = s.nsegs;
        g_sections = s.sections;
        g_nsections = s.nsections;
        g_entry_pref = s.entry_pref;
        g_image_pref_base = s.image_pref_base;
        g_slide = s.slide;
        g_image_actual = s.image_actual;
        g_routines_init_pref = s.routines_init_pref;
        g_chained_off = s.chained_off;
        g_chained_size = s.chained_size;
        g_bind_off = s.bind_off;
        g_bind_size = s.bind_size;
        g_weak_off = s.weak_off;
        g_weak_size = s.weak_size;
        g_lazy_off = s.lazy_off;
        g_lazy_size = s.lazy_size;
        g_rebase_off = s.rebase_off;
        g_rebase_size = s.rebase_size;
        g_symoff = s.symoff;
        g_nsyms = s.nsyms;
        g_stroff = s.stroff;
        g_strsize = s.strsize;
        g_indirect_off = s.indirect_off;
        g_nindirect = s.nindirect;
        g_exports_off = s.exports_off;
        g_exports_size = s.exports_size;
        g_libs = s.libs;
        g_libhandles = s.libhandles;
        g_nlibs = s.nlibs;
        g_rpaths = s.rpaths;
        g_nrpaths = s.nrpaths;
    }
}

// ---------------------------------------------------------------------------
// dep_phase1 / dep_phase2 (loader.c:433-486)
// ---------------------------------------------------------------------------

/// Port of `dep_phase1(const char *path)` (`loader.c:433-447`).
///
/// Saves the caller's globals, loads and maps the dependency at `path`
/// (`load_file && map_guest`, short-circuit as in C), registers its
/// exports *while it is the active image*, snapshots its post-map state
/// (rebaselined `slide`/`image_actual`/entry included, `ninits == 0`),
/// bumps `g_dep_images_count`, then unconditionally restores the
/// caller's globals. Returns the dependency snapshot, or `None` if
/// loading/mapping failed (`NULL` in C) — after the restore either way.
///
/// The restore does not undo the side effects above: the exports remain
/// registered, the count stays bumped, and the dependency's mapping and
/// file buffer stay alive behind the returned snapshot's pointers.
/// Binds are *not* applied here; that is [`dep_phase2`]'s job, once all
/// dependencies' exports are in.
pub fn dep_phase1(path: &CStr) -> Option<Box<LoaderSnap>> {
    if debug_inits() {
        eprintln!("DEBUG load_dep_image {}", path.to_string_lossy());
    }
    let mut snap = LoaderSnap::default();
    snap_save(&mut snap);

    let mut ds: Option<Box<LoaderSnap>> = None;

    if debug_inits() {
        eprintln!("DEBUG dep load_file...");
    }
    // C: `if (load_file(path) && map_guest())` — map_guest runs only if
    // load_file succeeded, and its globals are the dependency's.
    if unsafe { load_file(path.as_ptr()) } && unsafe { map_guest() } {
        if debug_inits() {
            // C: actual=%#llx slide=%#llx nsegs=%d, dependency's values.
            let (actual, slide, nsegs) = unsafe { (g_image_actual, g_slide, g_nsegs) };
            eprintln!("DEBUG dep mapped actual={actual:#x} slide={slide:#x} nsegs={nsegs}");
        }
        // Exports persist past the restore below: they live in the global
        // guest-symbol registry, not in any snapshot.
        unsafe { register_exports_current() };
        let mut dep = Box::new(LoaderSnap::default());
        snap_save(&mut dep);
        ds = Some(dep);
        unsafe { g_dep_images_count = g_dep_images_count.wrapping_add(1) };
        if debug_inits() {
            eprintln!("DEBUG dep exports done (phase1)");
        }
    }

    snap_restore(&snap);
    ds
}

/// Port of `dep_phase2(LoaderSnap *ds)` (`loader.c:448-486`); returns the
/// C `ok` flag (1/0) as `bool`.
///
/// Saves the caller's globals, restores the dependency's, and — with the
/// dependency active — applies its binds. On success (`ok`) it then, in
/// C order: scans its TLS image, registers every non-null
/// `__objc_catlist` entry as a category and every non-null
/// `__objc_classlist` entry as a class, patches image ivars, and finally
/// captures initializers into `ds` itself: `g_routines_init_pref` first
/// (already slide-adjusted by `map_guest`), then per section in order,
/// `S_INIT_FUNC_OFFSETS` entries rebased as `g_image_actual + offset`,
/// else `S_MOD_INIT_FUNC_POINTERS` entries taken verbatim from the
/// bound guest memory (non-zero only). Capture stops adding at 256
/// initializers; zero pointer entries do not consume a slot, while
/// offset entries are taken unconditionally. On bind failure nothing
/// is scanned, registered, patched, or captured.
///
/// The caller's globals are restored unconditionally at the end (the
/// debug line still prints first, with `ok` as 0/1). The restore does
/// not touch `ds->inits`/`ds->ninits`, nor anything the bind/scan/register
/// calls deposited in the global registries: both are meant to outlive
/// the dependency's brief reign as the active image.
pub fn dep_phase2(ds: &mut LoaderSnap) -> bool {
    let mut main_snap = LoaderSnap::default();
    snap_save(&mut main_snap);
    snap_restore(ds);

    if debug_inits() {
        // C: chained=%u bind=%u, read after the dependency restore.
        let (chained, bind) = unsafe { (g_chained_off, g_bind_size) };
        eprintln!("DEBUG dep applying binds chained={chained} bind={bind}");
    }

    let ok = unsafe { apply_image_binds() } == 0;
    if ok {
        unsafe { scan_tlv_image() };
    }

    if ok {
        // ObjC registration (loader.c:455-465): per section, in order.
        let mut si = 0usize;
        while si < current_nsections() {
            // SAFETY: as in C, `g_sections[si]` for `si < g_nsections` is a
            // live section record; fields are copied out before any call
            // that could swap the globals.
            let sec = unsafe { &*g_sections[si] };
            let sectname = sec.sectname;
            let addr = sec.addr;
            let size = sec.size;
            // SAFETY: guest arrays at `addr + g_slide` in the mapped image,
            // dereferenced exactly as the C original does.
            let base = unsafe { g_slide };
            if sectname_eq(&sectname, b"__objc_catlist") {
                let arr = addr.wrapping_add(base) as *const u64;
                for i in 0..(size / 8) as usize {
                    let v = unsafe { arr.add(i).read_unaligned() };
                    if v != 0 {
                        unsafe { guest_category_register(v) };
                    }
                }
            }
            // C: `strncmp(sec->sectname, "__objc_classlist", 16) == 0`.
            if sectname == *b"__objc_classlist" {
                let arr = addr.wrapping_add(base) as *const u64;
                for i in 0..(size / 8) as usize {
                    let v = unsafe { arr.add(i).read_unaligned() };
                    if v != 0 {
                        unsafe { guest_class_register(v) };
                    }
                }
            }
            si += 1;
        }
        unsafe { guest_patch_image_ivars() };
    }

    if ok {
        // Initializer capture (loader.c:468-481), still with the
        // dependency's globals active and its binds applied.
        ds.ninits = 0;
        let routines_init = unsafe { g_routines_init_pref };
        if routines_init != 0 {
            push_init(ds, routines_init);
        }
        let mut si = 0usize;
        while si < current_nsections() {
            // SAFETY: see the ObjC loop above.
            let sec = unsafe { &*g_sections[si] };
            let stype = sec.flags & SECTION_TYPE_MASK;
            let addr = sec.addr;
            let size = sec.size;
            let base = unsafe { g_slide };
            if stype == S_INIT_FUNC_OFFSETS {
                let arr = addr.wrapping_add(base) as *const u32;
                let count = size / 4;
                let mut i = 0u64;
                while i < count && ds.ninits >= 0 && (ds.ninits as usize) < MAX_SNAP_INITS {
                    // SAFETY: mapped guest memory, as the ObjC loop above.
                    let off = unsafe { arr.add(i as usize).read_unaligned() } as u64;
                    let image_actual = unsafe { g_image_actual };
                    push_init(ds, image_actual.wrapping_add(off));
                    i += 1;
                }
            } else if stype == S_MOD_INIT_FUNC_POINTERS {
                let arr = addr.wrapping_add(base) as *const u64;
                let count = size / 8;
                let mut i = 0u64;
                while i < count && ds.ninits >= 0 && (ds.ninits as usize) < MAX_SNAP_INITS {
                    // SAFETY: mapped guest memory, as the ObjC loop above.
                    let v = unsafe { arr.add(i as usize).read_unaligned() };
                    if v != 0 {
                        push_init(ds, v);
                    }
                    i += 1;
                }
            }
            si += 1;
        }
    }

    if debug_inits() {
        eprintln!("DEBUG dep binds ok={}", ok as c_int);
    }
    snap_restore(&main_snap);
    ok
}
