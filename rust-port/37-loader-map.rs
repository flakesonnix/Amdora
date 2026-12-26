//! Slice 37 — `loader.c`: guest image mapping (`map_guest`).
//!
//! C sources ported:
//! - `src/loader.c:253-278` — `map_guest` (reservation sizing and base,
//!   slide computation, per-segment `MAP_FIXED` mapping, file copy,
//!   protection application, `__PAGEZERO` handling).
//! - `src/loader.c:25` — `prot_of` (VM_PROT bits to `PROT_*` bits).
//! - `src/tl.h:34` — `align_up`.
//! - Loader globals the C code reads/writes (`g_file`, `g_slice_off`,
//!   `g_segs`/`g_nsegs`, `g_entry_pref`, `g_image_pref_base`, `g_slide`,
//!   `g_image_actual`, `g_routines_init_pref`; `src/loader.c:5-10`,
//!   `src/tl.h:104-110`), collapsed here into [`LoaderState`]. The
//!   extracted [`Segment`] fields mirror `segment_command_64` (as used
//!   via `g_segs`; layout in `src/macho.h:185-197`, VM_PROT bits in
//!   `src/macho.h:143-146`).
//! - `add_region` is only declared by this slice's call site
//!   (`src/tl.h:51`, defined in `src/memory.c:31`); it is injected as a
//!   callback instead of being ported.
//!
//! TODOs (verify before changing behaviour — C semantics are preserved
//! as written, quirks included):
//! - Replace the local [`Segment`], [`LoaderState`], [`align_up`],
//!   [`prot_of`] and constants with the shared definitions once all
//!   slices are integrated; every slice currently defines its own
//!   copies and they must be deduplicated. Supplying `file`/`segs`
//!   (extraction belongs to the `load_file` slice) and wiring the
//!   `add_region` callback to the real registry in `memory.c`
//!   (sorted merge of overlapping/adjacent ranges, locking, and
//!   `exit(126)` when full — none of that is reproduced here) are the
//!   integrator's job.
//! - C first computes `g_slide = g_image_actual - g_image_pref_base`
//!   and then immediately overwrites it with
//!   `g_slide = g_image_actual - lo`, also resetting
//!   `g_image_pref_base = lo` (`loader.c:260-264`). Only the final
//!   assignment is ported; when the lowest loadable segment is not
//!   `__TEXT`, `lo` differs from the base `load_file` recorded
//!   (`loader.c:65`), and rebasing math elsewhere relies on this reset.
//! - The C page granularity is the hard-coded literal `0x1000` in
//!   every sizing expression, not a host page query; preserved as
//!   [`PAGE_SIZE`] (the ARM64 host page is 16 KiB — do not "fix" this
//!   without checking the Mach-O alignment assumptions).
//! - `munmap` is declared for the integrator but never called: C
//!   unmaps neither the reservation nor partially mapped segments on
//!   the failure paths below, so mappings (and regions already
//!   registered) leak on `false`. Preserved as-is.
//! - A failing `mprotect` is ignored (C keeps the segment read-write);
//!   preserved. Entry-point adjustment is unconditional in C
//!   (`g_entry_pref += g_slide` even when it is 0), while
//!   `g_routines_init_pref` is only adjusted when non-zero; preserved.
//! - Malformed-input divergence (unreachable for well-formed Mach-O):
//!   C address arithmetic wraps unchecked and the file copy is an
//!   unchecked `memcpy` from `g_file + g_slice_off + fileoff`. Here
//!   address arithmetic still wraps like C `uint64_t`
//!   (`wrapping_add`/`wrapping_sub`), but the file source range (and
//!   `filesize <= align_up(vmsize)`) is bounds-checked and failure
//!   returns `false` instead of invoking undefined behaviour.
//! - `segname` comparison: C `strcmp` expects a NUL within the
//!   16 bytes; here the name ends at the first NUL (identical for the
//!   NUL-padded names Mach-O emits, e.g. `"__PAGEZERO"`).
//! - Reservation/segment diagnostics mirror C's `perror`/`fprintf`
//!   text via `last_os_error`; exact `strerror` wording may differ.

use std::io;
use std::os::raw::{c_int, c_void};
use std::ptr;

/// Page granularity hard-coded throughout C `map_guest` (`0x1000`).
pub const PAGE_SIZE: u64 = 0x1000;

// VM_PROT_* bits as stored in `segment_command_64.initprot`
// (`src/macho.h:144-146`).
pub const VM_PROT_READ: u32 = 0x1;
pub const VM_PROT_WRITE: u32 = 0x2;
pub const VM_PROT_EXECUTE: u32 = 0x4;

// `PROT_*` / `MAP_*` constants from `<sys/mman.h>` on the macOS host
// (linux `MAP_ANON` differs; everything else used here agrees).
pub const PROT_NONE: c_int = 0;
pub const PROT_READ: c_int = 0x1;
pub const PROT_WRITE: c_int = 0x2;
pub const PROT_EXEC: c_int = 0x4;
pub const MAP_PRIVATE: c_int = 0x0002;
pub const MAP_FIXED: c_int = 0x0010;
#[cfg(target_os = "macos")]
pub const MAP_ANON: c_int = 0x1000;
#[cfg(not(target_os = "macos"))]
pub const MAP_ANON: c_int = 0x20;

/// `MAP_FAILED`: `(void *)-1`.
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

extern "C" {
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    // Declared for the integrator's possible rollback use; C never
    // calls it here (see module TODO).
    #[allow(dead_code)]
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
}

/// Port of `align_up(v, a)` (`src/tl.h:34`): `(v + a - 1) & ~(a - 1)`,
/// with `uint64_t` wraparound as in C.
#[inline]
pub fn align_up(v: u64, a: u64) -> u64 {
    v.wrapping_add(a.wrapping_sub(1)) & !(a.wrapping_sub(1))
}

/// Port of `prot_of(p)` (`src/loader.c:25`): VM_PROT bits to host
/// `PROT_*` bits. `p` is the bit pattern of `initprot`.
pub fn prot_of(p: u32) -> c_int {
    let mut r = 0;
    if p & VM_PROT_READ != 0 {
        r |= PROT_READ;
    }
    if p & VM_PROT_WRITE != 0 {
        r |= PROT_WRITE;
    }
    if p & VM_PROT_EXECUTE != 0 {
        r |= PROT_EXEC;
    }
    r
}

/// The `segment_command_64` fields `map_guest` reads, extracted from
/// the file image (C keeps pointers into `g_file` in `g_segs`).
/// `initprot` is the VM_PROT bit pattern applied after mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub segname: [u8; 16],
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub initprot: u32,
}

impl Segment {
    /// Segment name up to the first NUL byte (see module TODO).
    pub fn segname_bytes(&self) -> &[u8] {
        let end = self
            .segname
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.segname.len());
        &self.segname[..end]
    }

    /// Name for diagnostics; empty if not valid UTF-8.
    pub fn segname_str(&self) -> &str {
        std::str::from_utf8(self.segname_bytes()).unwrap_or("")
    }

    /// C `!strcmp(s->segname, "__PAGEZERO")`.
    pub fn is_pagezero(&self) -> bool {
        self.segname_bytes() == b"__PAGEZERO"
    }
}

/// Loader state `map_guest` reads and mutates: the C globals
/// `g_file`/`g_slice_off`/`g_segs` (as borrowed slices) plus
/// `g_entry_pref`, `g_image_pref_base`, `g_slide`, `g_image_actual`
/// and `g_routines_init_pref`.
#[derive(Debug, Clone)]
pub struct LoaderState<'a> {
    /// Whole file buffer (`g_file`); `slice_off` indexes into it.
    pub file: &'a [u8],
    /// Offset of the Mach-O slice within `file` (`g_slice_off`).
    pub slice_off: u64,
    /// All segments of the image (`g_segs[..g_nsegs]`).
    pub segs: &'a [Segment],
    pub entry_pref: u64,
    pub image_pref_base: u64,
    pub slide: u64,
    pub image_actual: u64,
    pub routines_init_pref: u64,
}

/// Port of `bool map_guest(void)` (`src/loader.c:253-278`).
///
/// Reserves the whole image span at a kernel-chosen address, derives
/// the slide from the lowest loadable segment, maps each segment with
/// `MAP_FIXED` at `vmaddr + slide`, copies its file bytes, applies
/// `initprot`, and registers each mapped range via `add_region`
/// (`actual .. actual + align_up(vmsize)`). `__PAGEZERO` and
/// zero-size segments are skipped in both passes. Returns `false`
/// (leaving any partial mappings in place, as in C) when there are no
/// loadable segments or a mapping fails.
pub fn map_guest<F: FnMut(u64, u64)>(state: &mut LoaderState<'_>, add_region: &mut F) -> bool {
    let file = state.file;
    let segs = state.segs;

    // Reservation sizing: lowest vmaddr to highest vmaddr+vmsize over
    // the loadable (non-__PAGEZERO, non-empty) segments.
    let mut lo: u64 = u64::MAX;
    let mut hi: u64 = 0;
    for s in segs {
        if s.is_pagezero() || s.vmsize == 0 {
            continue;
        }
        if s.vmaddr < lo {
            lo = s.vmaddr;
        }
        let end = s.vmaddr.wrapping_add(s.vmsize);
        if end > hi {
            hi = end;
        }
    }
    if hi <= lo {
        eprintln!("tl-run: no loadable segments");
        return false;
    }

    // Reserve the span anonymously, PROT_NONE, at a kernel-chosen base.
    let span = align_up(hi.wrapping_sub(lo), PAGE_SIZE);
    let res = unsafe {
        mmap(
            ptr::null_mut(),
            span as usize,
            PROT_NONE,
            MAP_ANON | MAP_PRIVATE,
            -1,
            0,
        )
    };
    if res == MAP_FAILED {
        let err = io::Error::last_os_error();
        eprintln!("tl-run: reserve guest address space: {err}");
        return false;
    }

    // Slide from the minimum vmaddr (C's first, immediately
    // overwritten, computation against g_image_pref_base is omitted;
    // see module TODO).
    state.image_actual = res as usize as u64;
    state.slide = state.image_actual.wrapping_sub(lo);
    state.image_pref_base = lo;

    for s in segs {
        if s.is_pagezero() || s.vmsize == 0 {
            continue;
        }
        let actual = s.vmaddr.wrapping_add(state.slide);
        let sz = align_up(s.vmsize, PAGE_SIZE);
        // Fresh RW anonymous mapping pinned at vmaddr+slide,
        // inside the reservation made above.
        let m = unsafe {
            mmap(
                actual as *mut c_void,
                sz as usize,
                PROT_READ | PROT_WRITE,
                MAP_ANON | MAP_PRIVATE | MAP_FIXED,
                -1,
                0,
            )
        };
        if m == MAP_FAILED {
            let err = io::Error::last_os_error();
            eprintln!(
                "tl-run: mmap segment {} at {:#x} failed: {err}",
                s.segname_str(),
                actual
            );
            return false;
        }
        if s.filesize != 0 {
            // C: memcpy(actual, g_file + g_slice_off + fileoff, filesize).
            // Bounds-checked here (see module TODO); the source range
            // is gathered before the copy so no state is borrowed
            // across it.
            let bounds = state
                .slice_off
                .checked_add(s.fileoff)
                .and_then(|start| start.checked_add(s.filesize).map(|end| (start, end)));
            let src = match bounds {
                Some((start, end)) if s.filesize <= sz => {
                    file.get(start as usize..end as usize)
                }
                _ => None,
            };
            let Some(src) = src else {
                eprintln!(
                    "tl-run: mmap segment {} at {:#x} failed: file range out of bounds",
                    s.segname_str(),
                    actual
                );
                return false;
            };
            // SAFETY: `src` is a validated slice of `filesize` bytes
            // and `actual` is the fresh RW mapping of `sz >= filesize`
            // bytes just created above.
            unsafe {
                ptr::copy_nonoverlapping(src.as_ptr(), actual as *mut u8, src.len());
            }
        }
        // Apply the segment's initial protection; on failure C keeps
        // the RW mapping, so the result is deliberately ignored.
        let _ = unsafe { mprotect(actual as *mut c_void, sz as usize, prot_of(s.initprot)) };
        add_region(actual, actual.wrapping_add(sz));
    }

    // Preferred entry/init addresses become actual addresses.
    state.entry_pref = state.entry_pref.wrapping_add(state.slide);
    if state.routines_init_pref != 0 {
        state.routines_init_pref = state.routines_init_pref.wrapping_add(state.slide);
    }
    true
}
