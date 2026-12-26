//! Slice 50 — `loader.c`: segment protections (`prot_of`) and applying
//! an image's binds (`apply_image_binds`).
//!
//! C sources ported:
//! - `src/loader.c:25` — `prot_of`: VM_PROT bits to host `PROT_*` bits.
//! - `src/loader.c:383-394` — `apply_image_binds`: raise every loadable
//!   segment to RW, run the bind dispatch in C order, then restore each
//!   segment to its `initprot`.
//! - `src/tl.h:34` — `align_up` (the `0x1000` granularity in both
//!   `mprotect` loops).
//! - The loader globals the function reads (`g_segs`/`g_nsegs`,
//!   `g_slide`, `g_chained_off`, `g_rebase_*`, `g_bind_*`, `g_weak_*`,
//!   `g_lazy_*`; `src/loader.c:8-12`, `src/tl.h:108-111`), collapsed
//!   into [`BindsState`] for the safe core.
//! - The three callees are *not* ported here, only dispatched to:
//!   `apply_chained` (`loader.c:170`), `apply_bind_stream`
//!   (`loader.c:126`, classic rebase/bind streams), and
//!   `apply_indirect_fallback` (`loader.c:234`, slice 40). The safe
//!   core takes them through the [`BindApplier`] trait; the
//!   `extern "C"` drop-in wrapper at the bottom wires them to the C
//!   functions.
//! - `segment_command_64` layout and VM_PROT bits reproduced locally
//!   from `src/macho.h:185-197` and `src/macho.h:143-146` (the system
//!   `<mach-o/loader.h>` values `loader.c` uses are numerically the
//!   same: READ 1, WRITE 2, EXECUTE 4).
//!
//! Dispatch semantics preserved exactly:
//! - Both protection loops skip `__PAGEZERO` segments and zero-`vmsize`
//!   segments, and map at `vmaddr + g_slide` over
//!   `align_up(vmsize, 0x1000)` bytes.
//! - Order is fixed and fail-fast: chained fixups (gated on
//!   `g_chained_off != 0` — note: *off*, not size), then rebase, bind,
//!   weak-bind, lazy-bind classic streams (each gated on its non-zero
//!   size). Success of an earlier pass does not skip later ones.
//! - `applied` is set only by a chained pass returning `> 0` or by a
//!   successful regular bind stream. Rebase/weak/lazy successes do not
//!   set it, so the indirect fallback still runs after e.g. a
//!   rebase-only image (see [`needs_indirect_fallback`]).
//!
//! TODOs (verify before changing behaviour — C semantics are preserved
//! as written, quirks included):
//! - Deduplicate the local [`SegmentCommand64`], [`align_up`],
//!   [`prot_of`], constants and [`needs_indirect_fallback`] with the
//!   shared definitions once all slices are integrated (slices 37, 40
//!   and 45 already define their own copies of some of these).
//! - `apply_chained`, `apply_bind_stream` and `apply_indirect_fallback`
//!   are all `static` in `loader.c`. The `extern "C"` declarations in
//!   the drop-in wrapper below will not link until the integrator
//!   un-statics them (or ports them and drops the declarations);
//!   `g_chained_size` is never consulted by either `apply_image_binds`
//!   or `apply_chained`, so it is omitted from [`BindsState`].
//! - Early returns skip the restore loop (preserved bug): *every*
//!   `-1` return — chained, rebase, bind, weak or lazy failure —
//!   returns immediately, leaving all segments RW instead of restored
//!   to `initprot`, and skipping any later streams and the indirect
//!   fallback. Do not "fix" this with a guard/destructor without
//!   deciding it is intended; it is observable in C today.
//! - `mprotect` results are ignored in both loops, exactly as C
//!   ignores them (a failed RW raise means the binds then write to a
//!   still-read-only segment; a failed restore silently keeps RW).
//! - The page granularity is the hard-coded literal `0x1000`, not a
//!   host page query; preserved as [`PAGE_SIZE`] (see slice 37).
//! - Snapshot divergence: the safe core works on segment copies and
//!   offset/size scalars taken at entry, while C re-reads the globals
//!   in every loop and phase. This only differs if a callee swapped
//!   the loader globals mid-call; none of the three callees does
//!   (`dep_phase2`, slice 45, swaps only around the whole call).
//! - Defensive divergences that only trigger where C would crash or
//!   read out of bounds: `g_nsegs` is clamped to `0..=64` (the C array
//!   capacity) and null `g_segs[i]` entries are skipped. Address
//!   arithmetic still wraps like C `uint64_t` (`wrapping_add`).
//! - `segname` comparison: C `strcmp` expects a NUL within the
//!   16 bytes; here the name ends at the first NUL (identical for the
//!   NUL-padded names Mach-O emits, e.g. `"__PAGEZERO"`).
//! - `initprot` is an `int32_t` in C, implicitly converted to the
//!   `uint32_t` parameter of `prot_of`; preserved with `as u32`.
//!   Bits other than R/W/X (e.g. `VM_PROT_COPY`) are dropped, so an
//!   `initprot` without R/W/X restores to `PROT_NONE` (0), as in C.

use std::ffi::{c_int, c_void};

/// Page granularity hard-coded in both C `mprotect` loops (`0x1000`).
pub const PAGE_SIZE: u64 = 0x1000;

// VM_PROT_* bits as stored in `segment_command_64.initprot`
// (`src/macho.h:144-146`).
pub const VM_PROT_READ: u32 = 0x1;
pub const VM_PROT_WRITE: u32 = 0x2;
pub const VM_PROT_EXECUTE: u32 = 0x4;

// `PROT_*` constants from `<sys/mman.h>` on the macOS host (the values
// used here agree on Linux as well).
pub const PROT_NONE: c_int = 0;
pub const PROT_READ: c_int = 0x1;
pub const PROT_WRITE: c_int = 0x2;
pub const PROT_EXEC: c_int = 0x4;

/// Port of `align_up(v, a)` (`src/tl.h:34`): `(v + a - 1) & ~(a - 1)`,
/// with `uint64_t` wraparound as in C.
#[inline]
pub fn align_up(v: u64, a: u64) -> u64 {
    v.wrapping_add(a.wrapping_sub(1)) & !(a.wrapping_sub(1))
}

/// Port of `prot_of(p)` (`src/loader.c:25`): VM_PROT bits to host
/// `PROT_*` bits. Only READ/WRITE/EXECUTE are mapped; every other bit
/// in `p` is dropped (so `prot_of(0)` is `PROT_NONE`).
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

/// Whether the indirect-symbol fallback must run after the bind
/// dispatch, mirroring C's single `applied` flag in
/// `apply_image_binds`: `applied` is set only by a successful chained
/// pass or a successful regular (non-rebase) bind stream — rebase,
/// weak-bind and lazy-bind streams deliberately do not count, so the
/// fallback still runs (and may overwrite their slots) after them.
/// (Same helper as slice 40; deduplicate on integration.)
pub const fn needs_indirect_fallback(
    chained_applied: bool,
    classic_bind_applied: bool,
) -> bool {
    !chained_applied && !classic_bind_applied
}

/// `struct segment_command_64` (72 bytes), layout-compatible with
/// `src/macho.h:185-197`. Only `segname`, `vmaddr`, `vmsize` and
/// `initprot` are read by this slice; the remaining fields are kept,
/// in order, so the C-globals wrapper can copy records out of
/// `g_segs[]` verbatim.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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

const _: () = assert!(std::mem::size_of::<SegmentCommand64>() == 72);

impl SegmentCommand64 {
    /// Segment name up to the first NUL byte (see module TODO).
    pub fn segname_bytes(&self) -> &[u8] {
        let end = self
            .segname
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.segname.len());
        &self.segname[..end]
    }

    /// C `!strcmp(s->segname, "__PAGEZERO")`.
    pub fn is_pagezero(&self) -> bool {
        self.segname_bytes() == b"__PAGEZERO"
    }

    /// Whether the segment takes part in the protection loops:
    /// C skips it iff `!strcmp(segname, "__PAGEZERO") || !vmsize`,
    /// independently in the pre-bind and restore loops.
    pub fn is_loadable_segment(&self) -> bool {
        !self.is_pagezero() && self.vmsize != 0
    }
}

/// The loader state `apply_image_binds` reads: the segments
/// (`g_segs[..g_nsegs]`), the slide (`g_slide`), and the dyld
/// fixup-stream locations (`g_chained_off`, `g_rebase_*`, `g_bind_*`,
/// `g_weak_*`, `g_lazy_*`). `g_chained_size` is deliberately absent:
/// neither `apply_image_binds` nor `apply_chained` ever reads it.
#[derive(Debug, Clone, Copy)]
pub struct BindsState<'a> {
    /// All segments of the image.
    pub segs: &'a [SegmentCommand64],
    /// Slide added to preferred `vmaddr`s (`g_slide`).
    pub slide: u64,
    /// Chained-fixups file offset; the pass runs iff this is non-zero.
    pub chained_off: u32,
    pub rebase_off: u32,
    pub rebase_size: u32,
    pub bind_off: u32,
    pub bind_size: u32,
    pub weak_off: u32,
    pub weak_size: u32,
    pub lazy_off: u32,
    pub lazy_size: u32,
}

/// The bind passes `apply_image_binds` dispatches to, mirroring the
/// C functions' return conventions: `apply_chained` and
/// `apply_bind_stream` return a positive value on success (`1` in C),
/// `0` for "nothing applied" (`apply_chained` only, when it early-outs
/// on a zero chained offset), and a negative value on error (any
/// negative fails the whole call). `apply_indirect_fallback` returns
/// nothing in C.
pub trait BindApplier {
    /// C `apply_chained()` (`loader.c:170`).
    fn apply_chained(&mut self) -> c_int;
    /// C `apply_bind_stream(off, size, is_rebase)` (`loader.c:126`);
    /// `is_rebase` is C's second-stream flag (`1` for the rebase
    /// stream, `0` for bind/weak/lazy — note the different opcode
    /// numbering that flag selects in C).
    fn apply_bind_stream(&mut self, off: u32, size: u32, is_rebase: bool) -> c_int;
    /// C `apply_indirect_fallback()` (`loader.c:234`).
    fn apply_indirect_fallback(&mut self);
}

extern "C" {
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
}

/// One C protection loop: for each loadable segment, `mprotect` the
/// `align_up(vmsize, 0x1000)` bytes at `vmaddr + slide` to
/// `prot(seg)`. The result is ignored, as in C — see module TODO.
/// Address arithmetic wraps like C `uint64_t`.
fn mprotect_segments(
    segs: &[SegmentCommand64],
    slide: u64,
    prot: impl Fn(&SegmentCommand64) -> c_int,
) {
    for seg in segs {
        if !seg.is_loadable_segment() {
            continue;
        }
        let addr = seg.vmaddr.wrapping_add(slide);
        let len = align_up(seg.vmsize, PAGE_SIZE);
        // SAFETY: `addr`/`len` are the guest segment range `map_guest`
        // created for this image, exactly the range C passes to
        // `mprotect`; on an unmapped range `mprotect` merely fails
        // (and the failure is ignored, as in C).
        let _ = unsafe { mprotect(addr as *mut c_void, len as usize, prot(seg)) };
    }
}

/// Port of `apply_image_binds()` (`src/loader.c:383-394`), returning
/// the C `int` result: `0` on success, `-1` on the first failing
/// bind pass.
///
/// Raises every loadable segment to RW, then dispatches in C order —
/// chained (`chained_off != 0`), rebase, bind, weak-bind, lazy-bind
/// (each classic stream gated on its non-zero size, rebase with
/// `is_rebase = true`, the rest with `false`) — runs the indirect
/// fallback iff nothing counted as applied (see
/// [`needs_indirect_fallback`]), and finally restores each segment
/// to `prot_of(initprot)`.
///
/// Any failing pass returns `-1` immediately: later streams, the
/// fallback and the restore loop are all skipped and the segments
/// stay RW. This is C's behaviour, preserved deliberately (see the
/// module TODO).
pub fn apply_image_binds_with<A: BindApplier>(
    state: &BindsState<'_>,
    applier: &mut A,
) -> c_int {
    // Pre-bind pass: every loadable segment RW (result ignored).
    mprotect_segments(state.segs, state.slide, |_| PROT_READ | PROT_WRITE);

    let mut applied = false;
    if state.chained_off != 0 {
        let r = applier.apply_chained();
        if r < 0 {
            return -1; // restore loop skipped, as in C
        }
        applied = r > 0;
    }
    if state.rebase_size != 0
        && applier.apply_bind_stream(state.rebase_off, state.rebase_size, true) < 0
    {
        return -1; // restore loop skipped, as in C
    }
    if state.bind_size != 0 {
        if applier.apply_bind_stream(state.bind_off, state.bind_size, false) < 0 {
            return -1; // restore loop skipped, as in C
        }
        applied = true;
    }
    if state.weak_size != 0
        && applier.apply_bind_stream(state.weak_off, state.weak_size, false) < 0
    {
        return -1; // restore loop skipped, as in C
    }
    if state.lazy_size != 0
        && applier.apply_bind_stream(state.lazy_off, state.lazy_size, false) < 0
    {
        return -1; // restore loop skipped, as in C
    }
    if !applied {
        applier.apply_indirect_fallback();
    }

    // Restore pass: back to each segment's initial protection
    // (result ignored, as in C).
    mprotect_segments(state.segs, state.slide, |seg| {
        prot_of(seg.initprot as u32)
    });
    0
}

// ---------------------------------------------------------------------------
// Drop-in C entry point over the loader globals
// ---------------------------------------------------------------------------

/// Maximum segments in `g_segs` (`loader.c:8`).
pub const MAX_SEGS: usize = 64;

extern "C" {
    // Loader globals owned by loader.c (tl.h:108-111).
    static mut g_segs: [*mut SegmentCommand64; MAX_SEGS];
    static mut g_nsegs: c_int;
    static mut g_slide: u64;
    static mut g_chained_off: u32;
    static mut g_rebase_off: u32;
    static mut g_rebase_size: u32;
    static mut g_bind_off: u32;
    static mut g_bind_size: u32;
    static mut g_weak_off: u32;
    static mut g_weak_size: u32;
    static mut g_lazy_off: u32;
    static mut g_lazy_size: u32;

    // loader.c — `static` there; the integrator must un-static them
    // (or port them) for this wrapper to link (see module TODO).
    fn apply_chained() -> c_int;
    fn apply_bind_stream(off: u32, size: u32, is_rebase: c_int) -> c_int;
    fn apply_indirect_fallback();
}

/// [`BindApplier`] backed by the C passes in `loader.c`.
struct CBindApplier;

impl BindApplier for CBindApplier {
    fn apply_chained(&mut self) -> c_int {
        unsafe { apply_chained() }
    }

    fn apply_bind_stream(&mut self, off: u32, size: u32, is_rebase: bool) -> c_int {
        unsafe { apply_bind_stream(off, size, is_rebase as c_int) }
    }

    fn apply_indirect_fallback(&mut self) {
        unsafe { apply_indirect_fallback() }
    }
}

/// Port of `int apply_image_binds(void)` (`src/tl.h:120`,
/// `src/loader.c:383`) over the C loader globals: snapshots the
/// segment records and scalars once at entry (see the module TODO on
/// C's per-phase re-reads), then runs [`apply_image_binds_with`] with
/// the C bind passes. `g_nsegs` is clamped to the `g_segs` capacity
/// and null entries are skipped, where C would read out of bounds /
/// dereference null.
#[no_mangle]
pub extern "C" fn apply_image_binds() -> c_int {
    let nsegs = unsafe { g_nsegs }.clamp(0, MAX_SEGS as c_int) as usize;
    let mut segs = Vec::with_capacity(nsegs);
    for i in 0..nsegs {
        let seg = unsafe { g_segs[i] };
        if !seg.is_null() {
            // SAFETY: `g_segs[i]` for `i < g_nsegs` points at a
            // `segment_command_64` inside the loaded file image, as
            // the C original assumes; the record is copied out before
            // any bind pass runs.
            segs.push(unsafe { *seg });
        }
    }
    let state = BindsState {
        segs: &segs,
        slide: unsafe { g_slide },
        chained_off: unsafe { g_chained_off },
        rebase_off: unsafe { g_rebase_off },
        rebase_size: unsafe { g_rebase_size },
        bind_off: unsafe { g_bind_off },
        bind_size: unsafe { g_bind_size },
        weak_off: unsafe { g_weak_off },
        weak_size: unsafe { g_weak_size },
        lazy_off: unsafe { g_lazy_off },
        lazy_size: unsafe { g_lazy_size },
    };
    apply_image_binds_with(&state, &mut CBindApplier)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records the dispatch order/arguments; the chained pass returns
    /// `chained_result`, and streams whose offset is `fail_off` fail.
    #[derive(Default)]
    struct Recording {
        chained_result: c_int,
        fail_off: Option<u32>,
        log: Vec<String>,
    }

    impl BindApplier for Recording {
        fn apply_chained(&mut self) -> c_int {
            self.log.push("chained".to_string());
            self.chained_result
        }

        fn apply_bind_stream(&mut self, off: u32, size: u32, is_rebase: bool) -> c_int {
            self.log.push(format!("stream:{off:#x}:{size:#x}:{is_rebase}"));
            if self.fail_off == Some(off) {
                -1
            } else {
                1
            }
        }

        fn apply_indirect_fallback(&mut self) {
            self.log.push("indirect".to_string());
        }
    }

    /// State with no segments (so no `mprotect` is attempted) and
    /// distinct offsets/sizes per stream, so arguments are checkable.
    fn test_state(
        chained_off: u32,
        rebase_size: u32,
        bind_size: u32,
        weak_size: u32,
        lazy_size: u32,
    ) -> BindsState<'static> {
        BindsState {
            segs: &[],
            slide: 0x100_0000,
            chained_off,
            rebase_off: 0x1000,
            rebase_size,
            bind_off: 0x2000,
            bind_size,
            weak_off: 0x3000,
            weak_size,
            lazy_off: 0x4000,
            lazy_size,
        }
    }

    #[test]
    fn prot_of_maps_only_rwx_bits() {
        assert_eq!(prot_of(0), PROT_NONE);
        assert_eq!(prot_of(VM_PROT_READ), PROT_READ);
        assert_eq!(prot_of(VM_PROT_WRITE), PROT_WRITE);
        assert_eq!(prot_of(VM_PROT_EXECUTE), PROT_EXEC);
        assert_eq!(
            prot_of(VM_PROT_READ | VM_PROT_WRITE | VM_PROT_EXECUTE),
            PROT_READ | PROT_WRITE | PROT_EXEC
        );
        // VM_PROT_COPY (0x8) and any other bits are dropped, as in C.
        assert_eq!(prot_of(0x8), PROT_NONE);
        assert_eq!(prot_of(VM_PROT_READ | 0xF8), PROT_READ);
    }

    #[test]
    fn align_up_page_rounding() {
        assert_eq!(align_up(0, PAGE_SIZE), 0);
        assert_eq!(align_up(1, PAGE_SIZE), 0x1000);
        assert_eq!(align_up(0x1000, PAGE_SIZE), 0x1000);
        assert_eq!(align_up(0x1001, PAGE_SIZE), 0x2000);
    }

    #[test]
    fn fallback_trigger_truth_table() {
        assert!(needs_indirect_fallback(false, false));
        assert!(!needs_indirect_fallback(true, false));
        assert!(!needs_indirect_fallback(false, true));
        assert!(!needs_indirect_fallback(true, true));
    }

    #[test]
    fn segment_skip_predicate() {
        let pagezero = SegmentCommand64 {
            segname: *b"__PAGEZERO\0\0\0\0\0\0",
            vmsize: 0x1000,
            ..Default::default()
        };
        assert!(pagezero.is_pagezero());
        assert!(!pagezero.is_loadable_segment());

        let text = SegmentCommand64 {
            segname: *b"__TEXT\0\0\0\0\0\0\0\0\0\0",
            vmsize: 0x4000,
            ..Default::default()
        };
        assert!(!text.is_pagezero());
        assert!(text.is_loadable_segment());

        let empty = SegmentCommand64 {
            vmsize: 0,
            ..text
        };
        assert!(!empty.is_loadable_segment());
    }

    #[test]
    fn full_dispatch_order_chained_then_classic() {
        let state = test_state(0x5000, 0x10, 0x20, 0x30, 0x40);
        let mut applier = Recording {
            chained_result: 1,
            ..Default::default()
        };
        assert_eq!(apply_image_binds_with(&state, &mut applier), 0);
        // Chained success does not skip the classic streams, and the
        // fallback does not run.
        assert_eq!(
            applier.log,
            [
                "chained",
                "stream:0x1000:0x10:true",
                "stream:0x2000:0x20:false",
                "stream:0x3000:0x30:false",
                "stream:0x4000:0x40:false",
            ]
        );
    }

    #[test]
    fn nothing_present_runs_only_fallback() {
        let state = test_state(0, 0, 0, 0, 0);
        let mut applier = Recording::default();
        assert_eq!(apply_image_binds_with(&state, &mut applier), 0);
        // chained_off == 0 gates the chained pass off entirely.
        assert_eq!(applier.log, ["indirect"]);
    }

    #[test]
    fn chained_returning_zero_still_falls_back() {
        // C: `applied = (r > 0)` — a 0 from apply_chained (its
        // no-chained-off early-out) does not count as applied.
        let state = test_state(0x5000, 0, 0, 0, 0);
        let mut applier = Recording::default();
        assert_eq!(apply_image_binds_with(&state, &mut applier), 0);
        assert_eq!(applier.log, ["chained", "indirect"]);
    }

    #[test]
    fn rebase_only_still_falls_back() {
        let state = test_state(0, 0x10, 0, 0, 0);
        let mut applier = Recording::default();
        assert_eq!(apply_image_binds_with(&state, &mut applier), 0);
        assert_eq!(applier.log, ["stream:0x1000:0x10:true", "indirect"]);
    }

    #[test]
    fn weak_and_lazy_only_still_fall_back() {
        let state = test_state(0, 0, 0, 0x30, 0x40);
        let mut applier = Recording::default();
        assert_eq!(apply_image_binds_with(&state, &mut applier), 0);
        assert_eq!(
            applier.log,
            [
                "stream:0x3000:0x30:false",
                "stream:0x4000:0x40:false",
                "indirect",
            ]
        );
    }

    #[test]
    fn bind_success_suppresses_fallback() {
        let state = test_state(0, 0, 0x20, 0, 0);
        let mut applier = Recording::default();
        assert_eq!(apply_image_binds_with(&state, &mut applier), 0);
        assert_eq!(applier.log, ["stream:0x2000:0x20:false"]);
    }

    #[test]
    fn chained_failure_returns_immediately() {
        let state = test_state(0x5000, 0x10, 0x20, 0x30, 0x40);
        let mut applier = Recording {
            chained_result: -1,
            ..Default::default()
        };
        assert_eq!(apply_image_binds_with(&state, &mut applier), -1);
        // No streams, no fallback (and, in C, no mprotect restore).
        assert_eq!(applier.log, ["chained"]);
    }

    #[test]
    fn rebase_failure_skips_bind_and_fallback() {
        let state = test_state(0, 0x10, 0x20, 0, 0);
        let mut applier = Recording {
            fail_off: Some(0x1000),
            ..Default::default()
        };
        assert_eq!(apply_image_binds_with(&state, &mut applier), -1);
        assert_eq!(applier.log, ["stream:0x1000:0x10:true"]);
    }

    #[test]
    fn bind_failure_is_fail_fast() {
        let state = test_state(0, 0x10, 0x20, 0x30, 0x40);
        let mut applier = Recording {
            fail_off: Some(0x2000),
            ..Default::default()
        };
        assert_eq!(apply_image_binds_with(&state, &mut applier), -1);
        // Weak/lazy never run and the fallback does not run either,
        // even though nothing was applied.
        assert_eq!(
            applier.log,
            ["stream:0x1000:0x10:true", "stream:0x2000:0x20:false"]
        );
    }
}
