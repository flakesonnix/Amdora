//! Slice 46 — `loader.c`: guest dependency loading (`load_guest_deps`).
//!
//! C sources ported:
//! - `src/loader.c:536-580` — `load_guest_deps`: BFS queue over the
//!   main image's non-system `LC_LOAD*` install names, transitive
//!   closure via each dep's own saved lib list, dedup by install
//!   string and by `realpath` candidate, `dep_phase1` mapping per
//!   dep, `resolve_reexports`, `dep_phase2` in load order, then
//!   init-func collection into `g_dep_inits` in reverse load order
//!   (dependencies first).
//! - `src/loader.c:395-405` — `LoaderSnap` (defined locally below).
//! - `src/loader.c:406-432` — `snap_save` / `snap_restore`.
//! - `src/loader.c:433-447` — `dep_phase1` (load + map + exports,
//!   snapshot, counter bump; global loader state restored).
//! - `src/loader.c:448-486` — `dep_phase2` (binds, TLV scan, ObjC
//!   class/cat registration, ivar patch, per-image init collection).
//! - `src/loader.c:487-489` — `is_system_libname`.
//! - `src/loader.c:490-505` — `search_basename_rec` (on `std::fs`; see
//!   its doc comment).
//! - `src/loader.c:506-509` — `path_dirname`.
//! - `src/loader.c:510-535` — `find_guest_lib`.
//! - `src/loader.c:287-299` — `resolve_reexports` is *called* here
//!   (`loader.c:569`); it is declared `extern "C"` below rather than
//!   duplicated (owned by the exports-trie slice).
//! - `src/loader.c:18`, `src/tl.h:93,117` — globals `g_dep_inits` /
//!   `g_ndep_inits`, `g_libs` / `g_nlibs` (declared `extern "C"`).
//!
//! Cap TODOs — known overflow bugs for large closures (e.g. Nix
//! store closures with well over a hundred dylibs); behaviour is
//! preserved exactly, caps are named so they can be fixed in one
//! place, but none of the truncations below is fixed here:
//! 1. `MAX_DEP_SNAPS` (64; C `dep_snaps[64]`, `loader.c:541,561`):
//!    beyond 64 deps, `dep_phase1`'s snapshot is freed and dropped —
//!    its mapping/exports stay registered, but `dep_phase2` (binds,
//!    TLV, ObjC, ivars) and its inits never run. Worse, C reads
//!    `ds->libs`/`ds->nlibs` *after* `free(ds)` on this path
//!    (`loader.c:561-565`), a use-after-free; this port captures the
//!    lib list before dropping (the intended, in-practice-observed
//!    behaviour). No diagnostic either way.
//! 2. `MAX_LOADED` (128; C `loaded[128]`, `loader.c:542,550,557`):
//!    once full, neither install strings nor realpaths are recorded
//!    any more, so dedup silently stops working for the rest of the
//!    closure: the same library is re-resolved, re-mapped by a fresh
//!    `dep_phase1`, and re-queued (caps 1 and 3 then decide which
//!    copy's binds/inits survive).
//! 3. `MAX_DEP_INITS` (512; C `g_dep_inits[512]`, `loader.c:18`,
//!    `src/tl.h:117`, consumer cap also 512 at `src/main.c:168`):
//!    reverse-order collection stops at 512, truncating the tail —
//!    the earliest-loaded images (the main executable's direct
//!    deps) lose their `__mod_init_func`/`__init` entries silently.
//! 4. Related caps feeding this slice, same failure mode:
//!    `MAX_SNAP_INITS` (256 per image, `loader.c:404,470,476,479`)
//!    and `MAX_LIBS` (32 `LC_LOAD*` names per image, `loader.c:82`
//!    in `load_file`; when the main image already fills `g_libs`,
//!    `before_libs..ds->nlibs` below is empty and no transitive
//!    edges are enqueued at all) and `MAX_RPATHS` (16, `loader.c:79`).
//! 5. Fix direction (not done here): grow `dep_snaps`/`loaded` as
//!    plain `Vec`s (the BFS queue already grows unboundedly via
//!    `realloc`, `loader.c:543` — the only uncapped structure), and
//!    raise/remove `g_dep_inits[512]` together with its `main.c`
//!    consumer; if any cap is retained, warn instead of silently
//!    freeing/truncating.
//!
//! Other porting notes:
//! - C `strdup`/`realloc`/`free` for the queue and `loaded` become
//!   owned `String`s in `Vec`s (`DepItem`); the explicit free loops
//!   (`loader.c:575-579`) become drop. Cloning `install`/`loader_dir`
//!   out of the queue per iteration replaces C's borrowed pointer,
//!   which Rust cannot hold across pushes to the same queue.
//! - The C 4096-byte path buffers (`cand`, `exec_dir`, `root`, ...)
//!   become `String`/`PathBuf` and no longer truncate >4095-char
//!   paths; counters C trusts (`g_nlibs`, `g_nsections`, ...,
//!   maintained by `load_file`'s caps) are clamped to their array
//!   bounds here for memory safety — identical when the invariant
//!   holds.
//! - `TL_DEBUG_INITS` gating uses `std::env::var_os` (the C
//!   `getenv(...) != NULL` test, including the empty-value case) and
//!   `eprintln!` instead of `fprintf(stderr, ...)`.
//! - Integration TODO: replace the local `LoaderSnap`,
//!   `SegmentCommand64`, `Section64`, `MachHeader64` and the
//!   `extern "C"` globals with the shared definitions once all
//!   slices are integrated; every slice currently defines its own
//!   copies and they must be deduplicated (cf. slice 04).

use std::ffi::{CStr, CString};
use std::fs;
use std::os::raw::{c_char, c_int, c_uchar, c_void};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Caps (see module-doc TODOs 1-4 for the known large-closure overflows)
// ---------------------------------------------------------------------------

/// C `LoaderSnap *dep_snaps[64]` (`loader.c:541`): deps beyond this
/// many phase-1 snapshots are dropped (C `free(ds)`) — no phase 2,
/// no inits. TODO: grow unbounded (module TODO 1/5).
pub const MAX_DEP_SNAPS: usize = 64;
/// C `char *loaded[128]` (`loader.c:542`): dedup stops recording
/// past this many entries, so dedup silently disables itself for
/// the rest of the closure. TODO: grow unbounded (module TODO 2/5).
pub const MAX_LOADED: usize = 128;
/// C `g_dep_inits[512]` (`loader.c:18`, `tl.h:117`): reverse-order
/// init collection truncates at this many entries. TODO: raise
/// together with the `main.c:168` consumer (module TODO 3/5).
pub const MAX_DEP_INITS: usize = 512;
/// C `g_libs[32]` / `LoaderSnap.libs[32]` (`tl.h:93`,
/// `loader.c:402`): per-image `LC_LOAD*` names recorded by
/// `load_file` (`loader.c:82`). TODO: grow (module TODO 4).
pub const MAX_LIBS: usize = 32;
/// C `LoaderSnap.inits[256]` (`loader.c:404`): per-image init
/// funcs collected by `dep_phase2`. TODO: grow (module TODO 4).
pub const MAX_SNAP_INITS: usize = 256;
/// C `g_segs[64]` (`loader.c:8`, `tl.h:108`).
pub const MAX_SEGS: usize = 64;
/// C `g_sections[1024]` (`loader.c:15`, `tl.h:114`).
pub const MAX_SECTIONS: usize = 1024;
/// C `g_rpaths[16]` (`loader.c:17`, `tl.h:116`). TODO: grow
/// (module TODO 4).
pub const MAX_RPATHS: usize = 16;
/// Depth argument of the recursive fallback search in
/// `find_guest_lib` (`search_basename_rec(root, 6, ...)`).
pub const SEARCH_DEPTH: c_int = 6;

/// `loader.h`: `SECTION_TYPE` mask over `section_64.flags`.
pub const SECTION_TYPE_MASK: u32 = 0xFF;
/// `loader.h`: section holds `__mod_init_func` pointers.
pub const S_MOD_INIT_FUNC_POINTERS: u32 = 0x9;
/// `loader.h`: section holds 32-bit offsets to init funcs.
pub const S_INIT_FUNC_OFFSETS: u32 = 0x16;

// ---------------------------------------------------------------------------
// Own extern "C" declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// `mach_header_64` (`loader.h`), opaque here: this slice only ever
/// copies the pointer through snapshots, never dereferences it.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MachHeader64 {
    pub magic: u32,
    pub cputype: i32,
    pub cpusubtype: i32,
    pub filetype: u32,
    pub ncmds: u32,
    pub sizeofcmds: u32,
    pub flags: u32,
    pub reserved: u32,
}

/// `segment_command_64` (`loader.h`); only the layout is reproduced
/// (this slice reads `segname` via section names only through
/// `Section64`/`snap_save`, but offsets must stay honest).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SegmentCommand64 {
    pub cmd: u32,
    pub cmdsize: u32,
    pub segname: [c_char; 16],
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub maxprot: c_int,
    pub initprot: c_int,
    pub nsects: u32,
    pub flags: u32,
}

/// `section_64` (`loader.h`); `dep_phase2` reads `sectname`, `addr`,
/// `size` and `flags` (& `SECTION_TYPE_MASK`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Section64 {
    pub sectname: [c_char; 16],
    pub segname: [c_char; 16],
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

extern "C" {
    // Loader globals snapshot/restored by snap_save/snap_restore
    // (loader.c:5-17, tl.h:105-117).
    pub static mut g_file: *mut c_uchar;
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

    /// Main image's `LC_LOAD*` install names (`tl.h:93`,
    /// hostcall.c-owned storage).
    pub static mut g_libs: [*mut c_char; MAX_LIBS];
    pub static mut g_libhandles: [*mut c_void; MAX_LIBS];
    pub static mut g_nlibs: c_int;
    /// Main image's `LC_RPATH`s (`tl.h:116`).
    pub static mut g_rpaths: [*mut c_char; MAX_RPATHS];
    pub static mut g_nrpaths: c_int;
    /// Collected dep init funcs, deps-first (`tl.h:117`,
    /// loader.c:18). Cap: `MAX_DEP_INITS` (module TODO 3).
    pub static mut g_dep_inits: [u64; MAX_DEP_INITS];
    pub static mut g_ndep_inits: c_int;
    /// Phase-1 images mapped so far (`tl.h:97`).
    pub static mut g_dep_images_count: c_int;

    /// `loader.c:27` — parse `path` into the global loader state.
    pub fn load_file(path: *const c_char) -> bool;
    /// `loader.c:253` — mmap the current image at its slide.
    pub fn map_guest() -> bool;
    /// `loader.c:336` — walk the current image's exports trie.
    pub fn register_exports_current();
    /// `loader.c:287-299` — resolve deferred trie re-exports.
    pub fn resolve_reexports();
    /// `loader.c:383` — apply chained/classic binds for the
    /// restored image; `0` on success.
    pub fn apply_image_binds() -> c_int;
    /// `loader.c:354` — register the restored image's TLS descs.
    pub fn scan_tlv_image();
    /// `tl.h:81-82` — ObjC registration of the restored image.
    pub fn guest_category_register(cat: u64);
    pub fn guest_class_register(klass: u64);
    /// `tl.h:86`.
    pub fn guest_patch_image_ivars();
}

// ---------------------------------------------------------------------------
// LoaderSnap + snap_save / snap_restore (loader.c:395-432)
// ---------------------------------------------------------------------------

/// Local copy of C `LoaderSnap` (`loader.c:395-405`): a shallow
/// snapshot of all global loader state, so `dep_phase1` can load a
/// dep, `dep_phase2` can re-enter its state, and the main image's
/// state is restored afterwards. Strings/handles are borrowed
/// pointers exactly as in C (owned by the image that recorded
/// them); `inits[..ninits]` is rewritten by `dep_phase2`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LoaderSnap {
    pub file: *mut c_uchar,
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

/// Port of `snap_save` (`loader.c:406-419`), returning the snapshot
/// by value instead of filling an out-param. As in C, `ninits` is
/// reset to 0 (`loader.c:418`) and `inits` contents are not copied
/// (zeroed here; never read before `dep_phase2` rewrites them).
///
/// # Safety invariant
/// Loader globals are only touched from the loader thread, as in
/// C; callers must uphold the same single-threaded discipline.
fn snap_save() -> LoaderSnap {
    // SAFETY: plain copy-out of the loader globals (see invariant).
    unsafe {
        LoaderSnap {
            file: g_file,
            filesize: g_filesize,
            slice_off: g_slice_off,
            hdr: g_hdr,
            segs: g_segs,
            nsegs: g_nsegs,
            sections: g_sections,
            nsections: g_nsections,
            entry_pref: g_entry_pref,
            image_pref_base: g_image_pref_base,
            slide: g_slide,
            image_actual: g_image_actual,
            routines_init_pref: g_routines_init_pref,
            chained_off: g_chained_off,
            chained_size: g_chained_size,
            bind_off: g_bind_off,
            bind_size: g_bind_size,
            weak_off: g_weak_off,
            weak_size: g_weak_size,
            lazy_off: g_lazy_off,
            lazy_size: g_lazy_size,
            rebase_off: g_rebase_off,
            rebase_size: g_rebase_size,
            symoff: g_symoff,
            nsyms: g_nsyms,
            stroff: g_stroff,
            strsize: g_strsize,
            indirect_off: g_indirect_off,
            nindirect: g_nindirect,
            exports_off: g_exports_off,
            exports_size: g_exports_size,
            libs: g_libs,
            libhandles: g_libhandles,
            nlibs: g_nlibs,
            rpaths: g_rpaths,
            nrpaths: g_nrpaths,
            inits: [0; MAX_SNAP_INITS],
            ninits: 0,
        }
    }
}

/// Port of `snap_restore` (`loader.c:420-432`).
fn snap_restore(snap: &LoaderSnap) {
    // SAFETY: plain copy-in of the loader globals (see snap_save).
    unsafe {
        g_file = snap.file;
        g_filesize = snap.filesize;
        g_slice_off = snap.slice_off;
        g_hdr = snap.hdr;
        g_segs = snap.segs;
        g_nsegs = snap.nsegs;
        g_sections = snap.sections;
        g_nsections = snap.nsections;
        g_entry_pref = snap.entry_pref;
        g_image_pref_base = snap.image_pref_base;
        g_slide = snap.slide;
        g_image_actual = snap.image_actual;
        g_routines_init_pref = snap.routines_init_pref;
        g_chained_off = snap.chained_off;
        g_chained_size = snap.chained_size;
        g_bind_off = snap.bind_off;
        g_bind_size = snap.bind_size;
        g_weak_off = snap.weak_off;
        g_weak_size = snap.weak_size;
        g_lazy_off = snap.lazy_off;
        g_lazy_size = snap.lazy_size;
        g_rebase_off = snap.rebase_off;
        g_rebase_size = snap.rebase_size;
        g_symoff = snap.symoff;
        g_nsyms = snap.nsyms;
        g_stroff = snap.stroff;
        g_strsize = snap.strsize;
        g_indirect_off = snap.indirect_off;
        g_nindirect = snap.nindirect;
        g_exports_off = snap.exports_off;
        g_exports_size = snap.exports_size;
        g_libs = snap.libs;
        g_libhandles = snap.libhandles;
        g_nlibs = snap.nlibs;
        g_rpaths = snap.rpaths;
        g_nrpaths = snap.nrpaths;
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// `TL_DEBUG_INITS` set (C: `getenv("TL_DEBUG_INITS")`, true even
/// for an empty value).
fn debug_inits_enabled() -> bool {
    std::env::var_os("TL_DEBUG_INITS").is_some()
}

/// Owned copy of a C string (C `strdup`); null becomes empty (C
/// would dereference it — only reachable if a counter invariant
/// is already broken, so staying memory-safe costs nothing).
///
/// # Safety
/// `p` must be null or point to a valid NUL-terminated string.
unsafe fn c_str_to_string(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        // SAFETY: caller guarantees the C string is valid.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// Clamp a C counter to `0..=max` for indexing a fixed array (C
/// trusts counters maintained by `load_file`'s caps; identical
/// results when that invariant holds).
fn clamp_count(n: c_int, max: usize) -> usize {
    n.clamp(0, max as c_int) as usize
}

/// `section_64.sectname`: 16 bytes, NUL-padded, possibly not
/// NUL-terminated when exactly 16 chars (cf. C `strncmp(...,16)`).
fn section_name(sec: &Section64) -> String {
    let bytes: Vec<u8> = sec
        .sectname
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---------------------------------------------------------------------------
// dep_phase1 / dep_phase2 (loader.c:433-486)
// ---------------------------------------------------------------------------

/// Port of `dep_phase1` (`loader.c:433-447`): load + map `path`,
/// register its exports, snapshot its loader state, restore the
/// caller's state, and hand back the snapshot (`None` ≈ C `NULL`).
/// C `malloc`s the snapshot; here it is a `Box` (dropped by
/// `load_guest_deps`, subject to the `MAX_DEP_SNAPS` cap).
fn dep_phase1(path: &str) -> Option<Box<LoaderSnap>> {
    if debug_inits_enabled() {
        eprintln!("DEBUG load_dep_image {path}");
    }
    let snap = snap_save();
    let mut ds: Option<Box<LoaderSnap>> = None;
    if debug_inits_enabled() {
        eprintln!("DEBUG dep load_file...");
    }
    // C passes a NUL-terminated path; a Rust `&str` with an interior
    // NUL cannot be expressed and is treated as a failed load here
    // (install names come from C strings, so this cannot arise via
    // load_guest_deps).
    if let Ok(path_c) = CString::new(path) {
        // SAFETY: path_c outlives both calls; loader thread only.
        let loaded = unsafe { load_file(path_c.as_ptr()) };
        if loaded && unsafe { map_guest() } {
            if debug_inits_enabled() {
                // SAFETY: plain reads of loader globals.
                let (actual, slide, nsegs) =
                    unsafe { (g_image_actual, g_slide, g_nsegs) };
                eprintln!(
                    "DEBUG dep mapped actual={actual:#x} slide={slide:#x} nsegs={nsegs}"
                );
            }
            // SAFETY: loader globals now describe `path`'s image.
            unsafe { register_exports_current() };
            ds = Some(Box::new(snap_save()));
            // SAFETY: plain counter bump.
            unsafe { g_dep_images_count += 1 };
            if debug_inits_enabled() {
                eprintln!("DEBUG dep exports done (phase1)");
            }
        }
    }
    snap_restore(&snap);
    ds
}

/// Port of `dep_phase2` (`loader.c:448-486`): restore `ds`'s state,
/// apply its binds, scan its TLS, register its ObjC classes /
/// categories and patch its ivars, then collect its init funcs
/// into `ds.inits` (the `LC_ROUTINES_64` init first, then
/// `S_INIT_FUNC_OFFSETS` / `S_MOD_INIT_FUNC_POINTERS` sections, in
/// section order; capped at `MAX_SNAP_INITS`). Returns `ok` (binds
/// applied); the main image's state is restored either way.
fn dep_phase2(ds: &mut LoaderSnap) -> bool {
    let main_snap = snap_save();
    snap_restore(ds);
    if debug_inits_enabled() {
        // SAFETY: plain reads of the restored dep's globals.
        let (chained, bind) = unsafe { (g_chained_off, g_bind_size) };
        eprintln!("DEBUG dep applying binds chained={chained} bind={bind}");
    }
    // SAFETY: loader globals describe `ds`'s image.
    let ok = unsafe { apply_image_binds() } == 0;
    if ok {
        // SAFETY: as above.
        unsafe { scan_tlv_image() };
    }
    if ok {
        // SAFETY: plain reads of the restored dep's globals; the
        // section pointers were recorded by load_file for a live
        // mapping (null entries are skipped — C would crash there).
        let (slide, nsections) =
            unsafe { (g_slide, clamp_count(g_nsections, MAX_SECTIONS)) };
        for si in 0..nsections {
            let sec_ptr = unsafe { g_sections[si] };
            if sec_ptr.is_null() {
                continue;
            }
            // SAFETY: recorded section of the mapped dep image.
            let sec = unsafe { &*sec_ptr };
            let name = section_name(sec);
            if name == "__objc_catlist" {
                let arr =
                    sec.addr.wrapping_add(slide) as *const u64;
                for i in 0..(sec.size / 8) {
                    // SAFETY: `arr[i]` inside the mapped section.
                    let v = unsafe { *arr.add(i as usize) };
                    if v != 0 {
                        // SAFETY: guest category address in `ds`.
                        unsafe { guest_category_register(v) };
                    }
                }
            }
            // C: strncmp(16) — the 16-char field compared whole;
            // section_name() yields all 16 chars if unterminated.
            if name == "__objc_classlist" {
                let arr =
                    sec.addr.wrapping_add(slide) as *const u64;
                for i in 0..(sec.size / 8) {
                    // SAFETY: `arr[i]` inside the mapped section.
                    let v = unsafe { *arr.add(i as usize) };
                    if v != 0 {
                        // SAFETY: guest class address in `ds`.
                        unsafe { guest_class_register(v) };
                    }
                }
            }
        }
        // SAFETY: loader globals still describe `ds`'s image.
        unsafe { guest_patch_image_ivars() };
    }
    if ok {
        ds.ninits = 0;
        // SAFETY: plain reads of the restored dep's globals.
        let (routines_init, slide, image_actual, nsections) = unsafe {
            (
                g_routines_init_pref,
                g_slide,
                g_image_actual,
                clamp_count(g_nsections, MAX_SECTIONS),
            )
        };
        if routines_init != 0 && ds.ninits < MAX_SNAP_INITS as c_int {
            ds.inits[ds.ninits as usize] = routines_init;
            ds.ninits += 1;
        }
        for si in 0..nsections {
            // SAFETY: recorded section of the mapped dep image.
            let sec_ptr = unsafe { g_sections[si] };
            if sec_ptr.is_null() {
                continue;
            }
            // SAFETY: as above.
            let sec = unsafe { &*sec_ptr };
            let stype = sec.flags & SECTION_TYPE_MASK;
            if stype == S_INIT_FUNC_OFFSETS {
                let arr =
                    sec.addr.wrapping_add(slide) as *const u32;
                for i in 0..(sec.size / 4) {
                    if ds.ninits >= MAX_SNAP_INITS as c_int {
                        break;
                    }
                    // SAFETY: `arr[i]` inside the mapped section.
                    let off = unsafe { *arr.add(i as usize) };
                    ds.inits[ds.ninits as usize] =
                        image_actual.wrapping_add(off as u64);
                    ds.ninits += 1;
                }
            } else if stype == S_MOD_INIT_FUNC_POINTERS {
                let arr =
                    sec.addr.wrapping_add(slide) as *const u64;
                for i in 0..(sec.size / 8) {
                    if ds.ninits >= MAX_SNAP_INITS as c_int {
                        break;
                    }
                    // SAFETY: `arr[i]` inside the mapped section.
                    let v = unsafe { *arr.add(i as usize) };
                    if v != 0 {
                        ds.inits[ds.ninits as usize] = v;
                        ds.ninits += 1;
                    }
                }
            }
        }
    }
    if debug_inits_enabled() {
        eprintln!("DEBUG dep binds ok={}", ok as c_int);
    }
    snap_restore(&main_snap);
    ok
}

// ---------------------------------------------------------------------------
// is_system_libname / search_basename_rec / path_dirname / find_guest_lib
// (loader.c:487-535)
// ---------------------------------------------------------------------------

/// Port of `is_system_libname` (`loader.c:487-489`): `libSystem`,
/// `libobjc`, system frameworks, `libc++`/`libgcc`, SDL2/SDL3 and
/// the bare `libSystem.B.dylib` name are provided by the host and
/// never queued as guest deps.
fn is_system_libname(name: &str) -> bool {
    name.contains("libSDL2")
        || name.contains("libSDL3")
        || name.contains("/usr/lib/libSystem")
        || name.contains("/usr/lib/libobjc")
        || name.contains("/System/Library/Frameworks/")
        || name.contains("/usr/lib/libc++")
        || name.contains("/usr/lib/libgcc")
        || name == "libSystem.B.dylib"
}

/// Port of `search_basename_rec` (`loader.c:490-505`) on `std::fs`:
/// depth-first walk of `dir` (C `stat`s each entry, following
/// symlinks, and recurses into directories at `depth - 1`, stopping
/// at `depth < 0`) returning the first *regular file* whose file
/// name equals `base`. C builds paths with `"%s/%s"` in a 4096-byte
/// buffer; `PathBuf::join` differs only in the redundant separator
/// when `dir` ends in `/`, and paths no longer truncate.
fn search_basename_rec(dir: &Path, depth: c_int, base: &str) -> Option<PathBuf> {
    if depth < 0 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        // C skips "." and ".." explicitly; read_dir never yields
        // them, kept for parity.
        if file_name.to_str() == Some(".") || file_name.to_str() == Some("..") {
            continue;
        }
        let pth = entry.path();
        // C stat() (follows symlinks); failure skips the entry.
        let Ok(st) = fs::metadata(&pth) else {
            continue;
        };
        if st.is_file() && file_name.to_str() == Some(base) {
            return Some(pth);
        } else if st.is_dir() {
            if let Some(found) = search_basename_rec(&pth, depth - 1, base) {
                return Some(found);
            }
        }
    }
    None
}

/// Port of `path_dirname` (`loader.c:506-509`): everything before
/// the last `/`, or `"."` if there is none. Faithful quirk: a path
/// like `"/foo"` yields `""` (C writes the NUL over the `/`), not
/// `"/"` as `Path::parent` would give.
fn path_dirname(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => ".".to_string(),
    }
}

/// `cand` if it exists (C `access(cand, F_OK) == 0`), else `None`.
fn existing(cand: PathBuf) -> Option<PathBuf> {
    if cand.exists() {
        Some(cand)
    } else {
        None
    }
}

/// Replace the first occurrence of `token` (C `strstr` + splice).
fn replace_first_token(s: &str, token: &str, replacement: &str) -> String {
    match s.find(token) {
        Some(i) => format!(
            "{}{}{}",
            &s[..i],
            replacement,
            &s[i + token.len()..]
        ),
        None => s.to_string(),
    }
}

/// Port of `find_guest_lib` (`loader.c:510-535`): resolve an
/// install name to an on-disk candidate, trying in C order —
/// absolute path as-is; `@@HOMEBREW_CELLAR@@` / `@@HOMEBREW_PREFIX@@`
/// rebased onto `root`; `@rpath/<rest>` against each of the current
/// image's rpaths (with `@executable_path` substituted before
/// `@loader_path`, first occurrence each), then
/// `<loader_dir>/../lib/<base>` and `<exec_dir>/../lib/<base>`;
/// `@loader_path/<rest>`; `@executable_path/<rest>`; any other
/// relative name against `loader_dir`; finally a recursive
/// basename search under `root` to depth [`SEARCH_DEPTH`]. C
/// `strdup`s the hit (owned by the caller); here a `PathBuf`.
fn find_guest_lib(
    install: &str,
    loader_dir: &str,
    exec_dir: &str,
    root: &str,
) -> Option<PathBuf> {
    // C: basename = strrchr(install, '/') ? +1 : install.
    let base = install.rsplit('/').next().unwrap_or(install);

    if install.starts_with('/') {
        if let Some(found) = existing(PathBuf::from(install)) {
            return Some(found);
        }
    }
    if let Some(tok) = install.find("@@HOMEBREW_CELLAR@@") {
        let cand = format!("{root}{}", &install[tok + "@@HOMEBREW_CELLAR@@".len()..]);
        if let Some(found) = existing(PathBuf::from(cand)) {
            return Some(found);
        }
    }
    if let Some(tok) = install.find("@@HOMEBREW_PREFIX@@") {
        let cand = format!("{root}{}", &install[tok + "@@HOMEBREW_PREFIX@@".len()..]);
        if let Some(found) = existing(PathBuf::from(cand)) {
            return Some(found);
        }
    }
    if let Some(rest) = install.strip_prefix("@rpath/") {
        // SAFETY: g_rpaths[0..nrpaths] recorded by load_file.
        let nrpaths = unsafe { clamp_count(g_nrpaths, MAX_RPATHS) };
        for i in 0..nrpaths {
            // SAFETY: valid C string recorded by load_file.
            let rp0 = unsafe { c_str_to_string(g_rpaths[i]) };
            let rp = replace_first_token(
                &replace_first_token(&rp0, "@executable_path", exec_dir),
                "@loader_path",
                loader_dir,
            );
            if let Some(found) = existing(PathBuf::from(format!("{rp}/{rest}"))) {
                return Some(found);
            }
        }
        if let Some(found) =
            existing(PathBuf::from(format!("{loader_dir}/../lib/{base}")))
        {
            return Some(found);
        }
        if let Some(found) =
            existing(PathBuf::from(format!("{exec_dir}/../lib/{base}")))
        {
            return Some(found);
        }
    }
    if let Some(rest) = install.strip_prefix("@loader_path/") {
        if let Some(found) =
            existing(PathBuf::from(format!("{loader_dir}/{rest}")))
        {
            return Some(found);
        }
    }
    if let Some(rest) = install.strip_prefix("@executable_path/") {
        if let Some(found) = existing(PathBuf::from(format!("{exec_dir}/{rest}"))) {
            return Some(found);
        }
    }
    if !install.starts_with('/') {
        if let Some(found) =
            existing(PathBuf::from(format!("{loader_dir}/{install}")))
        {
            return Some(found);
        }
    }
    search_basename_rec(Path::new(root), SEARCH_DEPTH, base)
}

// ---------------------------------------------------------------------------
// load_guest_deps (loader.c:536-580)
// ---------------------------------------------------------------------------

/// BFS work item (C local `typedef struct { char *install; char
/// *loader_dir; } DepItem`, `loader.c:539`): a not-yet-resolved
/// install name plus the directory of the image that declared it
/// (for `@loader_path` / relative resolution).
struct DepItem {
    install: String,
    loader_dir: String,
}

/// Append to the BFS queue (C `PUSH_DEP` macro with `strdup`s;
/// the C capacity-doubling `realloc` is just `Vec` growth here).
fn push_dep(queue: &mut Vec<DepItem>, install: &str, loader_dir: &str) {
    queue.push(DepItem {
        install: install.to_string(),
        loader_dir: loader_dir.to_string(),
    });
}

/// Port of `load_guest_deps` (`loader.c:536-580`).
///
/// Breadth-first walk of the main image's non-system libraries:
/// seed the queue from `g_libs[..g_nlibs]` (loader dir =
/// `dirname(exec_path)`), then per queued install name —
/// skip if the install string was already seen or the resolved
/// `realpath` candidate was already seen (dedup list capped at
/// [`MAX_LOADED`], module TODO 2), map it with [`dep_phase1`]
/// (snapshot capped at [`MAX_DEP_SNAPS`], module TODO 1), and
/// enqueue its own non-system libs (re-read from the snapshot,
/// since `dep_phase1`'s restore truncated `g_libs` back). After
/// the closure is mapped: [`resolve_reexports`], [`dep_phase2`]
/// for every kept snapshot in load order, and finally the
/// per-image init funcs are appended to `g_dep_inits` in reverse
/// load order (dependencies first), capped at [`MAX_DEP_INITS`]
/// (module TODO 3). Queue, dedup list and snapshots are dropped
/// at the end, as C frees them (`loader.c:575-579`); the guest
/// mappings and registered exports persist for process life.
pub fn load_guest_deps(exec_path: &str) {
    let exec_dir = path_dirname(exec_path);
    // <root>/<formula>/<ver>/bin -> <root> (loader.c:538).
    let root = format!("{exec_dir}/../../..");

    let mut queue: Vec<DepItem> = Vec::new();
    // C `LoaderSnap *dep_snaps[64]` — enforced at push time below.
    let mut dep_snaps: Vec<Box<LoaderSnap>> = Vec::new();
    // C `char *loaded[128]` — enforced at push time below.
    let mut loaded: Vec<String> = Vec::new();

    // SAFETY: g_libs[0..g_nlibs] recorded by load_file for the main
    // image; clamp_count mirrors its MAX_LIBS cap.
    let main_nlibs = unsafe { clamp_count(g_nlibs, MAX_LIBS) };
    for i in 0..main_nlibs {
        // SAFETY: valid C string recorded by load_file.
        let lib = unsafe { c_str_to_string(g_libs[i]) };
        if !is_system_libname(&lib) {
            push_dep(&mut queue, &lib, &exec_dir);
        }
    }

    let mut qi = 0usize;
    while qi < queue.len() {
        // Clone out of the queue: C borrows queue[qi] across the
        // pushes below; Rust cannot hold that borrow. (C's `qi++`
        // happens on every path, including `continue`s.)
        let install = queue[qi].install.clone();
        let loader_dir = queue[qi].loader_dir.clone();
        qi += 1;

        if loaded.iter().any(|s| s == &install) {
            continue;
        }
        // Cap MAX_LOADED (module TODO 2): past it, C silently stops
        // recording and dedup above/below stops seeing new entries.
        // Note the install string is recorded even if resolution
        // below fails, exactly as in C.
        if loaded.len() < MAX_LOADED {
            loaded.push(install.clone());
        }

        let mut cand = find_guest_lib(&install, &loader_dir, &exec_dir, &root);
        if let Some(c) = &cand {
            // C: if(realpath(cand, rp)) cand = strdup(rp); — on
            // failure the unresolved candidate is kept as-is.
            if let Ok(rp) = fs::canonicalize(c) {
                cand = Some(rp);
            }
        }
        if debug_inits_enabled() {
            let cand_str = cand
                .as_ref()
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_else(|| "(null)".to_string());
            eprintln!("DEBUG dep install={install} cand={cand_str}");
        }
        let Some(cand) = cand else {
            continue;
        };
        let cand_str = cand.to_string_lossy().into_owned();
        if loaded.iter().any(|s| s == &cand_str) {
            continue;
        }
        if loaded.len() < MAX_LOADED {
            loaded.push(cand_str.clone());
        }

        // SAFETY: plain read of the main image's lib count.
        let before_libs = unsafe { clamp_count(g_nlibs, MAX_LIBS) };
        if let Some(ds) = dep_phase1(&cand_str) {
            let depdir = path_dirname(&cand_str);
            // Dep libs were appended to g_libs during load_file but
            // the snapshot restore truncated them; re-read from ds
            // (its saved libs list), loader.c:563-565. Captured
            // *before* the cap drop below: C frees ds at the cap
            // and then reads ds->libs anyway (use-after-free,
            // module TODO 1) — capturing first is the intended
            // behaviour without the UB.
            let ds_nlibs = clamp_count(ds.nlibs, MAX_LIBS);
            let new_libs: Vec<String> = (before_libs..ds_nlibs)
                .map(|j| {
                    // SAFETY: ds.libs[..ds.nlibs] recorded by the
                    // dep's load_file (clamped to MAX_LIBS).
                    unsafe { c_str_to_string(ds.libs[j]) }
                })
                .collect();
            // Cap MAX_DEP_SNAPS (module TODO 1): past it, C frees
            // ds — mapping/exports persist, phase2/inits never run.
            if dep_snaps.len() < MAX_DEP_SNAPS {
                dep_snaps.push(ds);
            }
            for lib in &new_libs {
                if !is_system_libname(lib) {
                    push_dep(&mut queue, lib, &depdir);
                }
            }
        }
        // free(cand): PathBuf/String drop here.
    }

    // SAFETY: all phase-1 mappings are registered; no loader state
    // of a dep is active at this point (dep_phase1 restored it).
    unsafe { resolve_reexports() };
    for ds in dep_snaps.iter_mut() {
        dep_phase2(ds);
    }
    // Dependencies-first: reverse load order (loader.c:571-574).
    // Cap MAX_DEP_INITS (module TODO 3): collection stops at 512
    // entries, truncating the earliest-loaded images' inits.
    for snap in dep_snaps.iter().rev() {
        let ninits = clamp_count(snap.ninits, MAX_SNAP_INITS);
        for &init in &snap.inits[..ninits] {
            // SAFETY: plain access to the capped global arrays.
            let n = unsafe { g_ndep_inits };
            if n >= MAX_DEP_INITS as c_int {
                break;
            }
            // SAFETY: n < MAX_DEP_INITS checked just above.
            unsafe {
                g_dep_inits[n as usize] = init;
                g_ndep_inits += 1;
            }
        }
    }
    // C frees dep_snaps[i], queue[i].*, queue and loaded[i] here
    // (loader.c:575-579) — Vec/Box drop does the same.
}
