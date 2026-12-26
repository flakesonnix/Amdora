//! Slice 43 — `loader.c` + `main.c`: initializer capture and the TLS
//! template scan.
//!
//! C sources ported:
//! - `src/loader.c:84` — `LC_ROUTINES_64` capture in `load_file`:
//!   `g_routines_init_pref = rc->init_address`, unconditionally, per
//!   command (so a second `LC_ROUTINES_64`, even with `init_address == 0`,
//!   overwrites the first).
//! - `src/loader.c:276` — `map_guest` context for that value: slid only
//!   when non-zero (`if (g_routines_init_pref) g_routines_init_pref +=
//!   g_slide`). Both capture sites below therefore receive an already
//!   slide-adjusted routines initializer.
//! - `src/loader.c:468-482` — the initializer-capture block of
//!   `dep_phase2`, gated on `ok` (binds applied successfully): reset
//!   `ds->ninits`, push `g_routines_init_pref` if non-zero, then per
//!   section in order push `S_INIT_FUNC_OFFSETS` entries as
//!   `g_image_actual + offset` (unconditionally, zero offsets included),
//!   else `S_MOD_INIT_FUNC_POINTERS` entries verbatim from the *bound*
//!   guest memory (non-zero only). Cap 256 (`LoaderSnap.inits[256]`,
//!   `loader.c:404`).
//! - `src/loader.c:572-574` — the tail of `load_guest_deps`: snapshots'
//!   captured initializers are appended to `g_dep_inits` in reverse
//!   load order (dependencies first), cap 512.
//! - `src/loader.c:354-382` — `scan_tlv_image`: pass 1 computes the
//!   image-wide TLS template (`__thread_data` assigns
//!   `template_addr`/`template_size`, each `__thread_bss` *adds* to
//!   `template_size`) and snapshots the `__thread_init` function list
//!   (`size / 8` pointers at `sec->addr + g_slide`, `malloc`-copied);
//!   pass 2 stamps one `TlvDesc` per `__thread_vars` descriptor
//!   (24-byte stride, `key = ++g_tlv_key_counter` written at `desc + 8`,
//!   table cap 8192).
//! - `src/main.c:165-181` — `run_mode` initializer collection: copy
//!   `g_dep_inits` first, then the main image's slid
//!   `g_routines_init_pref` if non-zero, then the main image's init
//!   sections exactly as in `dep_phase2` above. Cap 512
//!   (`uint64_t inits[512]`), plus the `TL_DEBUG_INITS` dump.
//! - `src/tl.h:100-102,109,114,117` — `TlvDesc`, `g_tlv`/`g_ntlv`/
//!   `g_tlv_key_counter`/`g_tlv_image_counter`, `g_slide`/`g_image_actual`/
//!   `g_image_pref_base`/`g_routines_init_pref`, `g_sections`/`g_nsections`,
//!   `g_dep_inits`/`g_ndep_inits` (storage stays C-owned; see TODOs).
//!   Mach-O constants/layouts are from `<mach-o/loader.h>`
//!   (`SECTION_TYPE` 0xff, `S_MOD_INIT_FUNC_POINTERS` 0x9,
//!   `S_INIT_FUNC_OFFSETS` 0x16, `LC_ROUTINES_64` 0x1a), reproduced
//!   locally below.
//!
//! Semantics preserved (quirks included):
//! - Post-bind reading: `S_MOD_INIT_FUNC_POINTERS` entries are read from
//!   guest memory only after `apply_image_binds`, so whatever the bind /
//!   rebase / chained-fixup streams wrote is taken verbatim — no PAC
//!   stripping, no region validation, exactly as C's raw dereference.
//! - Zero asymmetry: an `S_INIT_FUNC_OFFSETS` entry of 0 still consumes
//!   a slot and yields `g_image_actual`; a zero
//!   `S_MOD_INIT_FUNC_POINTERS` entry is skipped and consumes none.
//! - Caps are checked per push (`ninits < cap` in every C loop
//!   condition), so capture stops reading further entries once full.
//! - Template sizing order matters: `__thread_data` *assigns*
//!   `template_size`, `__thread_bss` *adds* — a bss section seen before
//!   any data section is overwritten by the later assignment.
//! - `__thread_init` is `n_init = (int)(size / 8)`; a positive count
//!   `malloc`-copies the list, a later `__thread_init` section replaces
//!   the pointer and leaks the earlier copy, and every record of the
//!   image shares the one pointer (never freed), as in C.
//! - `image_id = g_tlv_image_counter++` is consumed even when the image
//!   has no `__thread_vars` sections; keys are pre-incremented
//!   (`++g_tlv_key_counter`, first key is 1) and written to the guest
//!   descriptor at `desc + 8` *before* `g_ntlv++`, in C's order.
//!
//! TODOs (verify at integration; C behaviour preserved as written):
//! - Overlap/dedup: slice 45 (`45-loader-snapshot.rs`) already carries
//!   its own copy of the `dep_phase2` capture inline, and slice 70
//!   (`70-tls-bootstrap.rs`) carries its own `scan_tlv_image`. This file
//!   is the init-collection/TLS-template slice; at integration keep one
//!   implementation (and one `Section64`/`TlvDesc`) and drop the others.
//! - The globals stay C-owned (`g_sections`, `g_slide`, `g_image_actual`,
//!   `g_routines_init_pref`, `g_dep_inits`, `g_tlv`, …) and are accessed
//!   through the `extern "C"` declarations below, re-read on each use.
//!   [`capture_dep_inits_current`] / [`collect_main_inits_current`] /
//!   [`scan_tlv_image`] snapshot the section descriptors first; a null
//!   section pointer is skipped where C would crash dereferencing it
//!   (unreachable under loader invariants — defensive only).
//! - [`DepInitCapture`] mirrors only the `inits`/`ninits` tail of
//!   `LoaderSnap` (`loader.c:404-405`; the whole struct is slice 45's).
//!   The integrator should fold it back into that struct. On `!ok`,
//!   [`capture_dep_inits`] leaves `ninits` untouched, exactly as C
//!   leaves `ds->ninits` at whatever `snap_save` set (0).
//! - Guest arrays are read through raw pointers at `sec->addr + g_slide`
//!   with `read_unaligned`, exactly as C dereferences its typed arrays;
//!   there is no `rd_mem` validation or fault handling here. A null
//!   `malloc` for the `__thread_init` copy is dereferenced by the copy,
//!   as in C (unchecked there too).
//! - `main.c:182-188` (running each collected initializer under a saved
//!   `Cpu`, mapping failure to exit 126) is *not* ported here: it belongs
//!   to the `run_mode`/interp slices. This slice only collects.
//! - Debug output goes through `eprintln!` instead of
//!   `fprintf(stderr, …)` (same text; `TL_DEBUG_INITS` presence is
//!   re-tested with `getenv` at the original site).
//! - The task brief paraphrases the TLS init section as
//!   `__thread_init_funcs`; the C code matches sectname `__thread_init`
//!   (`loader.c:361`), which is what is ported.

use std::ffi::{c_char, c_int, c_void};
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (C / Mach-O literals, named once)
// ---------------------------------------------------------------------------

/// `LC_ROUTINES_64` (`<mach-o/loader.h>`): command carrying the
/// `init_address` captured at `loader.c:84`.
pub const LC_ROUTINES_64: u32 = 0x1a;
/// `SECTION_TYPE`: mask of the section-type byte in `section_64.flags`.
pub const SECTION_TYPE_MASK: u32 = 0xff;
/// `S_MOD_INIT_FUNC_POINTERS`: section of relocated initializer pointers
/// (8 bytes each), read post-bind.
pub const S_MOD_INIT_FUNC_POINTERS: u32 = 0x9;
/// `S_INIT_FUNC_OFFSETS`: section of 32-bit offsets from the image base
/// (4 bytes each).
pub const S_INIT_FUNC_OFFSETS: u32 = 0x16;

/// `LoaderSnap.inits[256]` capacity (`loader.c:404`): per-dependency
/// capture cap in `dep_phase2`.
pub const MAX_DEP_SNAP_INITS: usize = 256;
/// `g_dep_inits[512]` capacity (`loader.c:18`) and the `main.c:167`
/// run-list capacity: both collection caps are 512.
pub const MAX_DEP_INITS: usize = 512;
/// The `main.c` run list is `uint64_t inits[512]`.
pub const MAX_MAIN_INITS: usize = 512;
/// `g_sections[1024]` capacity (`tl.h:114`).
pub const MAX_SECTIONS: usize = 1024;
/// `g_tlv[8192]` capacity (`hostcall.c:29`, declared `tl.h:101`).
pub const MAX_TLV: usize = 8192;
/// `__thread_vars` descriptor stride: `sec->size / 24` records
/// (`loader.c:370`).
pub const TLV_DESC_SIZE: u64 = 24;
/// Guest offset of the descriptor key slot stamped by the scan
/// (`wr_mem(desc + 8, …)`, `loader.c:378`); Darwin `tlv_descriptor`
/// layout puts the key at +8.
pub const TLV_DESC_KEY_OFFSET: u64 = 8;

// ---------------------------------------------------------------------------
// Types defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// `struct section_64` (80 bytes) from `<mach-o/loader.h>`; only
/// `sectname`/`addr`/`size`/`flags` are read here, the rest keeps the
/// layout honest for the `g_sections[]` pointer array.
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

/// `struct routines_command_64` (72 bytes): `init_address` sits at byte
/// offset 16, after `cmd`/`cmdsize`/`reserved1`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RoutinesCommand64 {
    pub cmd: u32,
    pub cmdsize: u32,
    pub reserved1: u32,
    pub init_address: u64,
    pub init_module: u64,
    pub reserved2: u64,
    pub reserved3: u64,
    pub reserved4: u64,
    pub reserved5: u64,
    pub reserved6: u64,
}

/// `TlvDesc` (`tl.h:100`). `#[repr(C)]` keeps the C field order/layout
/// so the records can live in the C-owned `g_tlv[]` array:
/// `desc_addr` 0, `image_id` 8, `template_addr` 16, `template_size` 24,
/// `init_funcs` 32, `n_init_funcs` 40, `key` 44 — 56 bytes total.
/// `init_funcs` is the image-wide `malloc`'d snapshot shared by every
/// record of the image; it is never freed.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TlvDesc {
    pub desc_addr: u64,
    pub image_id: c_int,
    pub template_addr: u64,
    pub template_size: u64,
    pub init_funcs: *mut u64,
    pub n_init_funcs: c_int,
    pub key: c_int,
}

/// Output tail of `LoaderSnap` (`loader.c:404-405`): the `inits[256]` /
/// `ninits` pair `dep_phase2` fills. See the module TODO on folding
/// this back into slice 45's `LoaderSnap`.
#[derive(Clone, Copy, Debug)]
pub struct DepInitCapture {
    pub inits: [u64; MAX_DEP_SNAP_INITS],
    pub ninits: c_int,
}
impl Default for DepInitCapture {
    fn default() -> Self { Self { inits: [0; MAX_DEP_SNAP_INITS], ninits: 0 } }
}

/// Pass-1 result of [`scan_tlv_image`] (`loader.c:355-364`): the
/// image-wide TLS template plus the snapshot of `__thread_init`
/// pointers. `init_funcs` is a `malloc`'d array of `n_init_funcs`
/// entries (null when no positive-count `__thread_init` was seen),
/// shared by every record of the image and never freed, as in C.
#[derive(Clone, Copy, Debug, Default)]
pub struct TlvTemplateCapture {
    pub template_addr: u64,
    pub template_size: u64,
    pub init_funcs: *mut u64,
    pub n_init_funcs: c_int,
}

const _: () = assert!(std::mem::size_of::<Section64>() == 80);
const _: () = assert!(std::mem::size_of::<RoutinesCommand64>() == 72);
const _: () = assert!(std::mem::size_of::<TlvDesc>() == 48);

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    // Current-image loader state (tl.h:109,114,117; storage loader.c).
    pub static mut g_sections: [*mut Section64; MAX_SECTIONS];
    pub static mut g_nsections: c_int;
    pub static mut g_slide: u64;
    pub static mut g_image_actual: u64;
    pub static mut g_image_pref_base: u64;
    pub static mut g_routines_init_pref: u64;
    pub static mut g_dep_inits: [u64; MAX_DEP_INITS];
    pub static mut g_ndep_inits: c_int;
    // TLS registry storage (hostcall.c:29, declared tl.h:101-102).
    pub static mut g_tlv: [TlvDesc; MAX_TLV];
    pub static mut g_ntlv: c_int;
    pub static mut g_tlv_key_counter: c_int;
    pub static mut g_tlv_image_counter: c_int;

    /// `wr_mem(addr, v, size)` (`tl.h:55`): validated guest write; the
    /// scan writes the descriptor key with size 8, as in C.
    pub fn wr_mem(addr: u64, value: u64, size: c_int);
    /// `malloc(size)` — C's unchecked allocation for the
    /// `__thread_init` snapshot (`loader.c:363`).
    pub fn malloc(size: usize) -> *mut c_void;
    /// `getenv(name)` — presence test for `TL_DEBUG_INITS` (`main.c:181`).
    pub fn getenv(name: *const c_char) -> *mut c_char;
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// `strcmp(field, name) == 0` for a 16-byte Mach-O name field against
/// the NUL-terminated literal `name` (given without its terminator):
/// bytes must match up to `name.len()`, where both sides must be NUL.
/// All literals compared here are ≤ 14 bytes, so — as with C's
/// `strcmp` stopping at the shared NUL — the comparison is decided
/// inside the field.
fn sectname_eq(field: &[u8; 16], name: &[u8]) -> bool {
    for i in 0..16 {
        let lit = if i < name.len() { name[i] } else { 0 };
        if field[i] != lit {
            return false;
        }
        if lit == 0 {
            return true;
        }
    }
    name.len() >= 16
}

/// `sec->flags & SECTION_TYPE` (`loader.c:473`, `main.c:172`).
fn section_type(flags: u32) -> u32 {
    flags & SECTION_TYPE_MASK
}

/// Read one `u32` of a guest init array at `addr`, exactly as C's
/// `((uint32_t *)addr)[i]` dereference (`loader.c:475`, `main.c:174`).
///
/// # Safety
/// `addr` must point at mapped guest memory holding at least 4 readable
/// bytes — the same unchecked precondition C has on the mapped image.
unsafe fn read_u32_guest(addr: u64) -> u32 {
    unsafe { (addr as *const u32).read_unaligned() }
}

/// Read one `u64` of a guest init array at `addr`, exactly as C's
/// `((uint64_t *)addr)[i]` dereference (`loader.c:478`, `main.c:177`).
///
/// # Safety
/// `addr` must point at mapped guest memory holding at least 8 readable
/// bytes — the same unchecked precondition C has on the mapped image.
unsafe fn read_u64_guest(addr: u64) -> u64 {
    unsafe { (addr as *const u64).read_unaligned() }
}

/// Copy of the live section descriptors of the currently active image,
/// fields copied out of `g_sections[si]` before any guest read.
/// A null slot is skipped defensively (see TODOs); a non-positive or
/// over-capacity `g_nsections` is clamped, where C would loop on the
/// raw count.
fn current_sections() -> Vec<Section64> {
    let n = unsafe { g_nsections };
    let count = if n <= 0 {
        0
    } else if (n as usize) > MAX_SECTIONS {
        MAX_SECTIONS
    } else {
        n as usize
    };
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let sec = unsafe { g_sections[idx] };
        if !sec.is_null() {
            // SAFETY: loader invariant — live slots hold pointers to
            // live `section_64` records of the mapped image's file buffer.
            out.push(unsafe { *sec });
        }
    }
    out
}

/// `getenv("TL_DEBUG_INITS") != NULL`, re-tested at the debug site as
/// in C (`main.c:181`); any value, including empty, enables the dump.
fn debug_inits() -> bool {
    unsafe { !getenv(b"TL_DEBUG_INITS\0".as_ptr().cast::<c_char>()).is_null() }
}

// ---------------------------------------------------------------------------
// LC_ROUTINES_64 capture (loader.c:84) and its slide (loader.c:276)
// ---------------------------------------------------------------------------

/// `init_address` of an `LC_ROUTINES_64` command (`loader.c:84`):
/// `Some(rc->init_address)` iff `bytes` starts with an `LC_ROUTINES_64`
/// command word and reaches the `init_address` field (C checks neither
/// `cmdsize` nor length — it casts and reads; the length floor here is
/// the one safety deviation). The caller assigns
/// the result unconditionally, per command, so the last command wins —
/// including a zero `init_address` overwriting an earlier non-zero one.
///
/// `bytes` is the raw load-command area starting at the command; it is
/// read unaligned, as the C cast assumes the usual 8-byte command
/// alignment either way.
pub fn routines_init_address(bytes: &[u8]) -> Option<u64> {
    const INIT_ADDRESS_OFF: usize = 16; // cmd + cmdsize + reserved1
    if bytes.len() < INIT_ADDRESS_OFF + 8 {
        return None;
    }
    let cmd = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    if cmd != LC_ROUTINES_64 {
        return None;
    }
    let raw = &bytes[INIT_ADDRESS_OFF..INIT_ADDRESS_OFF + 8];
    Some(u64::from_le_bytes(raw.try_into().ok()?))
}

/// The `map_guest` slide adjustment (`loader.c:276`): a non-zero
/// preferred routines initializer is rebased by `slide`; zero stays
/// zero (and is then never captured by either collection site).
pub fn slide_routines_init_pref(pref: u64, slide: u64) -> u64 {
    if pref != 0 {
        pref.wrapping_add(slide)
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Section initializer walk (shared by dep_phase2 and run_mode)
// ---------------------------------------------------------------------------

/// Append one initializer under the C cap discipline: the value is
/// stored only while `count < cap`, and `count` advances only then
/// (`loader.c:470,476,479`; `main.c:169,175,178`).
fn push_capped(out: &mut [u64], count: &mut usize, cap: usize, v: u64) {
    if *count < cap && *count < out.len() {
        out[*count] = v;
        *count += 1;
    }
}

/// Append the initializers of one already-bound image's sections to
/// `out` (starting at `*count`), in C order: sections in table order;
/// per section, `sec->flags & SECTION_TYPE` selects exactly one arm
/// (the C `else if`):
///
/// - `S_INIT_FUNC_OFFSETS`: `size / 4` little-endian `u32` offsets at
///   `sec->addr + slide`, each pushed as `image_actual.wrapping_add(off)`
///   **unconditionally** — a zero offset pushes `image_actual` itself.
/// - `S_MOD_INIT_FUNC_POINTERS`: `size / 8` `u64` pointers at
///   `sec->addr + slide`, read from the bound image; zero entries are
///   skipped and do **not** consume a cap slot.
///
/// Reading stops entry-by-entry once `*count` reaches `cap`, mirroring
/// the `ninits < cap` conditions in the C loop headers.
///
/// # Safety
/// Dereferences guest memory at `sec->addr + slide` exactly as C does;
/// the slice must describe a mapped, bound image (see module TODOs).
pub fn collect_section_inits_into(
    sections: &[Section64],
    slide: u64,
    image_actual: u64,
    out: &mut [u64],
    count: &mut usize,
    cap: usize,
) {
    for sec in sections {
        match section_type(sec.flags) {
            S_INIT_FUNC_OFFSETS => {
                let arr = sec.addr.wrapping_add(slide);
                let n = sec.size / 4;
                let mut i: u64 = 0;
                while i < n && *count < cap {
                    // SAFETY: mapped guest array of `size / 4` u32s, as
                    // in the C dereference at loader.c:475.
                    let off = unsafe { read_u32_guest(arr.wrapping_add(i * 4)) } as u64;
                    push_capped(out, count, cap, image_actual.wrapping_add(off));
                    i += 1;
                }
            }
            S_MOD_INIT_FUNC_POINTERS => {
                let arr = sec.addr.wrapping_add(slide);
                let n = sec.size / 8;
                let mut i: u64 = 0;
                while i < n && *count < cap {
                    // SAFETY: mapped (and bound) guest array of
                    // `size / 8` pointers, as at loader.c:478.
                    let v = unsafe { read_u64_guest(arr.wrapping_add(i * 8)) };
                    if v != 0 {
                        push_capped(out, count, cap, v);
                    }
                    i += 1;
                }
            }
            _ => {}
        }
    }
}

/// Idiomatic Vec form of [`collect_section_inits_into`]: collect one
/// image's section initializers (no routines entry, no dep prefix)
/// into a fresh `Vec`, capped at `cap`.
pub fn collect_section_inits(
    sections: &[Section64],
    slide: u64,
    image_actual: u64,
    cap: usize,
) -> Vec<u64> {
    let mut buf = vec![0u64; cap];
    let mut count = 0usize;
    collect_section_inits_into(sections, slide, image_actual, &mut buf, &mut count, cap);
    buf.truncate(count);
    buf
}

// ---------------------------------------------------------------------------
// dep_phase2 capture (loader.c:468-482)
// ---------------------------------------------------------------------------

/// Port of the `dep_phase2` initializer capture (`loader.c:468-482`),
/// called *after* the dependency's binds succeeded (`ok`), while its
/// globals are active — i.e. with its already-slid `routines_init_pref`,
/// `slide` and `image_actual`.
///
/// On `ok`, `ds->ninits` is reset to 0, the routines initializer is
/// pushed first when non-zero, then the section walk appends
/// (cap [`MAX_DEP_SNAP_INITS`]). On `!ok` nothing is read or written:
/// C skips the whole block, leaving `ds->ninits` (zeroed by
/// `snap_save`, `loader.c:418`) and the stale `inits[]` untouched.
pub fn capture_dep_inits(
    ok: bool,
    routines_init_pref: u64,
    sections: &[Section64],
    slide: u64,
    image_actual: u64,
    ds: &mut DepInitCapture,
) {
    if !ok {
        return;
    }
    ds.ninits = 0;
    let mut count = 0usize;
    // C: `if (g_routines_init_pref && ds->ninits < 256) …` — after the
    // reset the cap test always passes; kept in push_capped regardless.
    if routines_init_pref != 0 {
        push_capped(&mut ds.inits, &mut count, MAX_DEP_SNAP_INITS, routines_init_pref);
    }
    collect_section_inits_into(
        sections,
        slide,
        image_actual,
        &mut ds.inits,
        &mut count,
        MAX_DEP_SNAP_INITS,
    );
    ds.ninits = count as c_int;
}

/// [`capture_dep_inits`] against the live globals: snapshots the
/// current (dependency) image's sections and reads its slid
/// `g_routines_init_pref` / `g_slide` / `g_image_actual`. The caller
/// owns the sequencing — this must run only post-bind, with the
/// dependency's globals active, exactly as in `dep_phase2`.
pub fn capture_dep_inits_current(ok: bool, ds: &mut DepInitCapture) {
    if !ok {
        return;
    }
    let sections = current_sections();
    let (routines, slide, image_actual) = unsafe {
        (g_routines_init_pref, g_slide, g_image_actual)
    };
    capture_dep_inits(ok, routines, &sections, slide, image_actual, ds);
}

// ---------------------------------------------------------------------------
// Dependency aggregation (loader.c:572-574) and main collection (main.c:165-181)
// ---------------------------------------------------------------------------

/// Port of the `load_guest_deps` tail (`loader.c:572-574`): append each
/// snapshot's captured initializers to the global `g_dep_inits` in
/// reverse load order (last loaded = deepest dependency runs first),
/// stopping at the 512 cap. Each group is one snapshot's
/// `inits[..ninits]`; groups are given in load order.
///
/// The pre-existing `g_ndep_inits` is respected (C appends to the
/// global, normally starting at 0): entries beyond the cap are dropped,
/// and a `g_ndep_inits` already at/over cap simply appends nothing.
pub fn append_dep_inits_reversed(groups: &[&[u64]]) {
    unsafe {
        for group in groups.iter().rev() {
            for &v in *group {
                // `>= 0` only excludes the negative-count state C
                // cannot produce (counter starts at 0, only grows).
                if g_ndep_inits >= 0 && g_ndep_inits < MAX_DEP_INITS as c_int {
                    g_dep_inits[g_ndep_inits as usize] = v;
                    g_ndep_inits += 1;
                } else {
                    // C's inner condition `g_ndep_inits < 512` failing
                    // ends this group's appends; later (earlier-loaded)
                    // groups likewise append nothing.
                    break;
                }
            }
            if g_ndep_inits >= MAX_DEP_INITS as c_int {
                break;
            }
        }
    }
}

/// Pure form of [`append_dep_inits_reversed`] starting from an empty
/// list: reverse-load-order concatenation truncated to 512. Handy for
/// callers that build the run list without touching the global.
pub fn aggregate_dep_inits(groups: &[&[u64]]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for group in groups.iter().rev() {
        for &v in *group {
            if out.len() >= MAX_DEP_INITS {
                return out;
            }
            out.push(v);
        }
    }
    out
}

/// Port of the `run_mode` collection (`main.c:166-180`): dependencies
/// first (already in dependencies-first order in `dep_inits`), then
/// the main image's slid routines initializer when non-zero, then its
/// section initializers — all under the single 512 cap, checked per
/// push. `dep_inits` is the caller's `g_dep_inits[..g_ndep_inits]`.
pub fn collect_main_inits(
    dep_inits: &[u64],
    routines_init_pref: u64,
    sections: &[Section64],
    slide: u64,
    image_actual: u64,
) -> Vec<u64> {
    let mut buf = vec![0u64; MAX_MAIN_INITS];
    let mut count = 0usize;
    for &v in dep_inits {
        if count >= MAX_MAIN_INITS {
            break;
        }
        push_capped(&mut buf, &mut count, MAX_MAIN_INITS, v);
    }
    if routines_init_pref != 0 {
        push_capped(&mut buf, &mut count, MAX_MAIN_INITS, routines_init_pref);
    }
    collect_section_inits_into(
        sections,
        slide,
        image_actual,
        &mut buf,
        &mut count,
        MAX_MAIN_INITS,
    );
    buf.truncate(count);
    buf
}

/// [`collect_main_inits`] against the live globals: `g_dep_inits`
/// (clamped to its 512 slots), the main image's slid
/// `g_routines_init_pref`, and a snapshot of its sections with the
/// current `g_slide` / `g_image_actual`.
pub fn collect_main_inits_current() -> Vec<u64> {
    let n = unsafe { g_ndep_inits };
    let dep_count = if n <= 0 {
        0
    } else if (n as usize) > MAX_DEP_INITS {
        MAX_DEP_INITS
    } else {
        n as usize
    };
    let mut dep_inits: Vec<u64> = Vec::with_capacity(dep_count);
    for idx in 0..dep_count {
        dep_inits.push(unsafe { g_dep_inits[idx] });
    }
    let sections = current_sections();
    let (routines, slide, image_actual) =
        unsafe { (g_routines_init_pref, g_slide, g_image_actual) };
    collect_main_inits(&dep_inits, routines, &sections, slide, image_actual)
}

/// The `TL_DEBUG_INITS` dump (`main.c:181`): header with the live
/// slide/actual/preferred-base, then every collected initializer.
/// No output unless the environment variable is present.
pub fn debug_print_main_inits(inits: &[u64]) {
    if debug_inits() {
        let (slide, actual, pref_base) =
            unsafe { (g_slide, g_image_actual, g_image_pref_base) };
        eprintln!(
            "DEBUG slide={slide:#x} actual={actual:#x} prefbase={pref_base:#x} ninits={}",
            inits.len()
        );
        for (ii, v) in inits.iter().enumerate() {
            eprintln!("DEBUG init[{ii}]={v:#x}");
        }
    }
}

// ---------------------------------------------------------------------------
// TLS template capture and scan_tlv_image (loader.c:354-382)
// ---------------------------------------------------------------------------

/// Pass 1 of `scan_tlv_image` (`loader.c:357-365`): walk the sections
/// of one image (already slid by `slide`) in order with the C
/// `if / else if` chain on sectname:
///
/// - `__thread_data`: `template_addr = sec.addr + slide`,
///   `template_size = sec.size` (**assignment** — last such section
///   wins, discarding any bss added so far);
/// - `__thread_bss`: `template_size += sec.size` (wrapping);
/// - `__thread_init`: `n_init_funcs = (sec->size / 8) as c_int`; when
///   positive, `malloc` a copy of that many `u64` pointers from
///   `sec->addr + slide`. A later `__thread_init` replaces the pointer
///   (leaking the earlier allocation, as C does); a non-positive count
///   leaves any earlier capture in place, as in C.
///
/// The returned `init_funcs` array is `malloc`'d and never freed,
/// shared by all of the image's records — the C ownership rule.
pub fn capture_tlv_template(sections: &[Section64], slide: u64) -> TlvTemplateCapture {
    let mut cap = TlvTemplateCapture::default();
    for sec in sections {
        if sectname_eq(&sec.sectname, b"__thread_data") {
            cap.template_addr = sec.addr.wrapping_add(slide);
            cap.template_size = sec.size;
        } else if sectname_eq(&sec.sectname, b"__thread_bss") {
            cap.template_size = cap.template_size.wrapping_add(sec.size);
        } else if sectname_eq(&sec.sectname, b"__thread_init") {
            cap.n_init_funcs = (sec.size / 8) as c_int;
            if cap.n_init_funcs > 0 {
                let n = cap.n_init_funcs as usize;
                // SAFETY: C does not check this `malloc`; a null result
                // faults in the copy exactly as in C (documented
                // precondition). The source is the mapped guest image
                // memory C `memcpy`s from directly.
                cap.init_funcs = unsafe { malloc(n * 8) } as *mut u64;
                let src = sec.addr.wrapping_add(slide) as *const u64;
                // SAFETY: `n * 8` bytes at the (possibly unaligned)
                // source, `malloc`'d destination of the same size —
                // the C `memcpy` verbatim.
                unsafe { ptr::copy_nonoverlapping(src, cap.init_funcs, n) };
            }
        }
    }
    cap
}

/// Port of `scan_tlv_image` (`loader.c:354-382`) for the currently
/// active image: pass 1 ([`capture_tlv_template`]), then
/// `image_id = g_tlv_image_counter++` (consumed unconditionally), then
/// pass 2 stamps one [`TlvDesc`] per `__thread_vars` descriptor —
/// `size / 24` per such section — until the 8192 table fills.
///
/// Per descriptor, in C's order (`loader.c:373-379`): fill
/// `desc_addr`/`image_id`/template/`init_funcs`/`n_init_funcs`, assign
/// `key = ++g_tlv_key_counter`, `wr_mem(desc + 8, (u64)key, 8)`
/// (the `c_int as u64` conversion sign-extends like C), then
/// `g_ntlv++`.
#[no_mangle]
pub extern "C" fn scan_tlv_image() {
    let slide = unsafe { g_slide };
    let sections = current_sections();
    let tmpl = capture_tlv_template(&sections, slide);

    // `int image_id = g_tlv_image_counter++;` — consumed unconditionally.
    let image_id = unsafe { g_tlv_image_counter };
    unsafe { g_tlv_image_counter = image_id.wrapping_add(1) };

    for sec in &sections {
        if !sectname_eq(&sec.sectname, b"__thread_vars") {
            continue;
        }
        let count = sec.size / TLV_DESC_SIZE;
        let mut i: u64 = 0;
        // C loop condition re-reads `g_ntlv` every iteration.
        while i < count && unsafe { g_ntlv } < MAX_TLV as c_int {
            let desc = sec
                .addr
                .wrapping_add(slide)
                .wrapping_add(i.wrapping_mul(TLV_DESC_SIZE));
            // `rec->key = ++g_tlv_key_counter;` (before the wr_mem).
            let key = unsafe { g_tlv_key_counter }.wrapping_add(1);
            unsafe {
                g_tlv_key_counter = key;
                // SAFETY: the loop condition guarantees
                // `0 <= g_ntlv < 8192` for loader-produced counts, so
                // the index is in bounds (negative-count states are
                // the documented C-UB precondition).
                let idx = g_ntlv as usize;
                let rec = &mut g_tlv[idx];
                rec.desc_addr = desc;
                rec.image_id = image_id;
                rec.template_addr = tmpl.template_addr;
                rec.template_size = tmpl.template_size;
                rec.init_funcs = tmpl.init_funcs;
                rec.n_init_funcs = tmpl.n_init_funcs;
                rec.key = key;
                wr_mem(desc.wrapping_add(TLV_DESC_KEY_OFFSET), key as u64, 8);
                g_ntlv = g_ntlv.wrapping_add(1);
            }
            i += 1;
        }
    }
}
