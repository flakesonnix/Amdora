//! Slice 38 — `loader.c`: dyld chained fixups (`apply_chained`).
//!
//! C sources ported:
//! - `src/loader.c:170-232` — `apply_chained()`: chained-fixup walking for
//!   pointer formats 1/2/6/9/12 (imports formats 1/2/3, rebase + bind walks).
//! - `src/tl.h:35` — `sext()` (used for the 19-bit ARM64E bind addend).
//! - `src/tl.h:54-55,80` — `rd_mem` / `wr_mem` / `resolve_symbol` decls.
//! - `src/tl.h:104-110` — globals `g_file`, `g_slice_off`, `g_chained_off`,
//!   `g_slide`, `g_image_actual`.
//! - `<mach-o/fixup-chains.h>` (included via `src/tl.h:21`) — layouts of
//!   `dyld_chained_fixups_header`, `dyld_chained_starts_in_image`,
//!   `dyld_chained_starts_in_segment`, `dyld_chained_import{,_addend,_addend64}`
//!   and the `DYLD_CHAINED_PTR_*` / `DYLD_CHAINED_IMPORT*` constants, defined
//!   locally below.
//!
//! TODOs (C semantics preserved as written, quirks included — verify
//! before changing behaviour):
//! - arm64e *authenticated* pointers are NOT signed: the C code discards
//!   `diversity` / `addrDiv` / `key` (auth rebase bits 32..51, auth bind
//!   bits 32..51) and writes a plain pointer (`g_image_actual +
//!   runtimeOffset`, resp. the unsigned resolved import address with the
//!   addend forced to 0). No `pacia/pacib/pacda/pacdb` signing is done, so
//!   guest code that authenticates such a pointer (e.g. `braa`, `ldraa`,
//!   `autia`+compare) will not see a valid PAC. This is preserved here;
//!   signing support (or stripping PAC at every guest use site) is a
//!   separate decision for the integrator.
//! - Format 2/6 binds have NO ordinal bounds check in C
//!   (`val = import_vals[ord] + ad` with `ord` up to 24 bits; `import_vals`
//!   is even NULL when `imports_count == 0`). That is UB in C on a
//!   malformed image. Here the slice index simply panics instead of
//!   reading out of bounds — the only place this port substitutes an
//!   abort for the C behaviour (the value computed for in-range ordinals
//!   is identical). The ARM64E branch, by contrast, does check
//!   `ord < imports_count` and writes 0, as in C.
//! - Any `pointer_format` other than 2 or 6 falls into the ARM64E branch
//!   in C (including formats 3/4/5/7/8/10/11/13/14, which this loader
//!   does not otherwise support). Preserved: the branch keys only off
//!   format 12 (24-bit bind ordinal) and format 1 (vmaddr rebase).
//! - `DYLD_CHAINED_PTR_START_MULTI` lists are scanned with the C caps
//!   (at most 64 starts, at most 200 chain-start entries) but, as in C,
//!   with no check that `idx + k` stays within the segment's
//!   `chain_starts` pool; a malformed image reads past the starts data
//!   into whatever follows it in `g_file`. Kept faithful; add a bounds
//!   check against `seg->size`/`g_filesize` when integrating if desired.
//! - No validation of `starts_offset` / `imports_offset` /
//!   `symbols_offset` / `seg_info_offset` against the chained-fixups
//!   payload size (`g_chained_size` is never consulted), and
//!   `symbols_format` is ignored (import names are always read as plain
//!   NUL-terminated strings at `symbols_offset + name_offset`), as in C.
//! - The per-chain walk stops silently after 100000 fixups (`guard` in
//!   C), leaving the remainder of the chain unprocessed with no error;
//!   preserved. `next` offsets of 0 end a chain, as in C.
//! - ARM64E unauthenticated rebases mask the target to 43 bits, dropping
//!   the `high8` field (bits 43..50) entirely — unlike format 2, which
//!   re-emits `high8` at bits 56..63. Preserved.
//! - Format 6 rebases discard both the `high8`-preserving computation
//!   and the slide: C first computes the format-2 value, then overwrites
//!   it with `g_image_actual + tgt` (vm-offset form). Preserved exactly
//!   (see `decode_chain_ptr` below).
//! - Format 2/6 bind addends (bits 24..31) are zero-extended, NOT
//!   sign-extended — unlike the 19-bit ARM64E unauthenticated bind
//!   addend, which goes through `sext`. Preserved.
//! - Integrate the `extern "C"` globals/functions below with the shared
//!   definitions from the other slices; `apply_chained` snapshots
//!   `g_slide`/`g_image_actual` once at entry (C re-reads the globals on
//!   every fixup, which is unobservable while the loader is
//!   single-threaded, as it is when binds are applied).

use std::ffi::{c_char, c_void};
use std::ptr;

// ---- pointer formats (dyld_chained_starts_in_segment.pointer_format) ----

/// `DYLD_CHAINED_PTR_ARM64E` (1): stride 8, unauthenticated target is a vmaddr.
pub const DYLD_CHAINED_PTR_ARM64E: u16 = 1;
/// `DYLD_CHAINED_PTR_64` (2): target is a vmaddr.
pub const DYLD_CHAINED_PTR_64: u16 = 2;
/// `DYLD_CHAINED_PTR_64_OFFSET` (6): target is a vm offset from the image base.
pub const DYLD_CHAINED_PTR_64_OFFSET: u16 = 6;
/// `DYLD_CHAINED_PTR_ARM64E_USERLAND` (9): unauthenticated target is a vm offset.
pub const DYLD_CHAINED_PTR_ARM64E_USERLAND: u16 = 9;
/// `DYLD_CHAINED_PTR_ARM64E_USERLAND24` (12): like 9, but bind ordinals are 24-bit.
pub const DYLD_CHAINED_PTR_ARM64E_USERLAND24: u16 = 12;

// ---- page_start sentinels ----

/// `DYLD_CHAINED_PTR_START_NONE`: page has no fixups.
pub const DYLD_CHAINED_PTR_START_NONE: u16 = 0xFFFF;
/// `DYLD_CHAINED_PTR_START_MULTI`: page_start entry indexes the chain-starts pool.
pub const DYLD_CHAINED_PTR_START_MULTI: u16 = 0x8000;
/// `DYLD_CHAINED_PTR_START_LAST`: last entry of a MULTI chain-starts list.
pub const DYLD_CHAINED_PTR_START_LAST: u16 = 0x8000;

// ---- imports formats (dyld_chained_fixups_header.imports_format) ----

/// `DYLD_CHAINED_IMPORT`: no addend.
pub const DYLD_CHAINED_IMPORT: u32 = 1;
/// `DYLD_CHAINED_IMPORT_ADDEND`: 32-bit addend per import.
pub const DYLD_CHAINED_IMPORT_ADDEND: u32 = 2;
/// `DYLD_CHAINED_IMPORT_ADDEND64`: 64-bit addend per import.
pub const DYLD_CHAINED_IMPORT_ADDEND64: u32 = 3;

/// C caps in the MULTI branch (`loader.c:194,197`): at most 64 starts per
/// page are collected, scanning at most 200 pool entries.
const MAX_STARTS_PER_PAGE: usize = 64;
const MAX_MULTI_SCAN: usize = 200;
/// C walk cap (`loader.c:201`): a single chain is followed at most this
/// many fixups before being abandoned silently.
const MAX_CHAIN_FIXUPS: usize = 100_000;

// ---- chained-fixups layouts (local mirrors of <mach-o/fixup-chains.h>) ----

/// `struct dyld_chained_fixups_header` — payload of `LC_DYLD_CHAINED_FIXUPS`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DyldChainedFixupsHeader {
    pub fixups_version: u32,
    pub starts_offset: u32,
    pub imports_offset: u32,
    pub symbols_offset: u32,
    pub imports_count: u32,
    pub imports_format: u32,
    pub symbols_format: u32,
}

/// `struct dyld_chained_starts_in_image`. The trailing `seg_info_offset[1]`
/// is really an array of `seg_count` entries, followed by the pool of
/// `dyld_chained_starts_in_segment` data; accessed by pointer arithmetic
/// below, exactly as in C.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DyldChainedStartsInImage {
    pub seg_count: u32,
    pub seg_info_offset: [u32; 1],
}

/// `struct dyld_chained_starts_in_segment`. `page_start[1]` is really
/// `page_count` entries, followed by the `chain_starts` pool used by
/// `DYLD_CHAINED_PTR_START_MULTI` pages.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DyldChainedStartsInSegment {
    pub size: u32,
    pub page_size: u16,
    pub pointer_format: u16,
    pub segment_offset: u64,
    pub max_valid_pointer: u32,
    pub page_count: u16,
    pub page_start: [u16; 1],
}

/// `struct dyld_chained_import`: bitfield `lib_ordinal:8, weak_import:1,
/// name_offset:23` in one little-endian word — `name_offset` is bits 31..9.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DyldChainedImport {
    word: u32,
}

impl DyldChainedImport {
    /// `name_offset`: the 23-bit field above `lib_ordinal`/`weak_import`.
    pub const fn name_offset(&self) -> u32 {
        (self.word >> 9) & 0x7F_FFFF
    }
}

/// `struct dyld_chained_import_addend`: import word + `int32_t addend`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DyldChainedImportAddend {
    word: u32,
    pub addend: i32,
}

impl DyldChainedImportAddend {
    /// `name_offset`, as in [`DyldChainedImport`].
    pub const fn name_offset(&self) -> u32 {
        (self.word >> 9) & 0x7F_FFFF
    }
}

/// `struct dyld_chained_import_addend64`: bitfield `lib_ordinal:16,
/// weak_import:1, reserved:15, name_offset:32` plus `uint64_t addend` —
/// `name_offset` is the high 32 bits of the first word.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DyldChainedImportAddend64 {
    word: u64,
    pub addend: u64,
}

impl DyldChainedImportAddend64 {
    /// `name_offset`: bits 63..32 of the first word.
    pub const fn name_offset(&self) -> u32 {
        (self.word >> 32) as u32
    }
}

const _: () = assert!(std::mem::size_of::<DyldChainedFixupsHeader>() == 28);
const _: () = assert!(std::mem::size_of::<DyldChainedStartsInImage>() == 8);
const _: () = assert!(std::mem::size_of::<DyldChainedStartsInSegment>() == 24);
const _: () = assert!(std::mem::size_of::<DyldChainedImport>() == 4);
const _: () = assert!(std::mem::size_of::<DyldChainedImportAddend>() == 8);
const _: () = assert!(std::mem::size_of::<DyldChainedImportAddend64>() == 16);

// ---- C state and helpers used by apply_chained (src/tl.h) ----

extern "C" {
    /// `unsigned char *g_file` (`tl.h:105`): the loaded file image.
    static mut g_file: *mut u8;
    /// `uint64_t g_slice_off` (`tl.h:106`): offset of the Mach-O slice.
    static mut g_slice_off: u64;
    /// `uint32_t g_chained_off` (`tl.h:110`): file offset of the
    /// `LC_DYLD_CHAINED_FIXUPS` payload, 0 when absent.
    static mut g_chained_off: u32;
    /// `uint64_t g_slide` (`tl.h:109`): `g_image_actual - preferred base`.
    static mut g_slide: u64;
    /// `uint64_t g_image_actual` (`tl.h:109`): actual mapped image base.
    static mut g_image_actual: u64;

    /// `uint64_t rd_mem(uint64_t addr, int size)` (`tl.h:54`).
    fn rd_mem(addr: u64, size: i32) -> u64;
    /// `void wr_mem(uint64_t addr, uint64_t v, int size)` (`tl.h:55`).
    fn wr_mem(addr: u64, v: u64, size: i32);
    /// `void* resolve_symbol(const char *sym)` (`tl.h:80`).
    fn resolve_symbol(sym: *const c_char) -> *mut c_void;
}

/// Port of `sext(v, bits)` (`tl.h:35`): sign-extend the low `bits` of `v`.
/// Only called below with `bits == 19`, as in C.
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    let m = 1u64 << (bits - 1);
    (v ^ m).wrapping_sub(m) as i64
}

/// Decodes one raw chained pointer into `(next_offset, value)` — the
/// `val`/`nextoff` pair computed at `loader.c:202-223`.
///
/// Formats 2 (`DYLD_CHAINED_PTR_64`) and 6 (`DYLD_CHAINED_PTR_64_OFFSET`)
/// use the 64-bit layout (`bind` bit 63, `next` bits 62..51, 4-byte
/// stride):
/// - bind: `ordinal` bits 23..0 (NO bounds check in C — see module TODO),
///   `addend` bits 31..24 zero-extended (0..=255, never sign-extended);
///   `value = import_vals[ordinal] + addend`.
/// - rebase: `target` bits 35..0, `high8` bits 43..36. Format 2 emits
///   `(high8 << 56) | ((target + slide) & mask36)`; format 6 then
///   *overwrites* that with `image_actual + target` (target is a vm
///   offset, so `high8` and the slide-masking are both discarded),
///   exactly as in C.
///
/// Every other format takes the ARM64E layout (`auth` bit 63, `bind`
/// bit 62, `next` bits 61..51, 4-byte stride):
/// - bind: ordinal bits 15..0 (bits 23..0 for format 12); addend is the
///   19-bit signed field at bits 50..32 when unauthenticated, and 0 when
///   authenticated (the auth layout's diversity/key fields occupy that
///   space and are ignored — no PAC signing, see module TODO). Ordinals
///   `>= imports_count` yield 0.
/// - rebase: unauthenticated target is bits 42..0 (`high8` at bits
///   50..43 is dropped); authenticated target is the 32-bit
///   `runtimeOffset` at bits 31..0 (diversity/addrDiv/key dropped, again
///   without signing). Format 1 unauthenticated is the only vmaddr
///   form (`target + slide`); formats 9/12 and every authenticated
///   rebase use the vm-offset form (`image_actual + target`).
///
/// All arithmetic wraps modulo 2^64, mirroring the C `uint64_t` math.
fn decode_chain_ptr(
    raw: u64,
    pointer_format: u16,
    slide: u64,
    image_actual: u64,
    imports_count: u32,
    import_vals: &[u64],
) -> (u64, u64) {
    if pointer_format == DYLD_CHAINED_PTR_64 || pointer_format == DYLD_CHAINED_PTR_64_OFFSET {
        // DYLD_CHAINED_PTR_64 / _OFFSET (loader.c:204-207)
        let bind = (raw >> 63) & 1;
        let nextoff = ((raw >> 51) & 0xFFF) * 4;
        if bind == 1 {
            let ord = (raw & 0xFF_FFFF) as usize;
            let ad = ((raw >> 24) & 0xFF) as i64; // zero-extended, as in C
            // No bounds check in C (UB there on OOB); indexing panics here.
            (nextoff, import_vals[ord].wrapping_add(ad as u64))
        } else {
            let tgt = raw & 0xF_FFFF_FFFF; // 36-bit target
            let high8 = (raw >> 36) & 0xFF;
            let mut val = (high8 << 56) | (tgt.wrapping_add(slide) & 0xF_FFFF_FFFF);
            if pointer_format == DYLD_CHAINED_PTR_64_OFFSET {
                // Format 6: target is a vm offset; C discards the
                // high8/slide result above and rebases from the image base.
                val = image_actual.wrapping_add(tgt);
            }
            (nextoff, val)
        }
    } else {
        // ARM64E family: formats 1, 9, 12 (loader.c:208-222)
        let auth = (raw >> 63) & 1;
        let bind = (raw >> 62) & 1;
        let nextoff = ((raw >> 51) & 0x7FF) * 4;
        if bind == 1 {
            let ord = if pointer_format == DYLD_CHAINED_PTR_ARM64E_USERLAND24 {
                raw & 0xFF_FFFF // format 12: 24-bit ordinal
            } else {
                raw & 0xFFFF // formats 1/9: 16-bit ordinal
            };
            // Authenticated binds read no addend (diversity/key ignored,
            // no PAC signing); unauthenticated read the signed 19-bit field.
            let ad: i64 = if auth == 0 { sext((raw >> 32) & 0x7_FFFF, 19) } else { 0 };
            let val = if ord < u64::from(imports_count) {
                import_vals[ord as usize].wrapping_add(ad as u64)
            } else {
                0
            };
            (nextoff, val)
        } else {
            let tgt = if auth == 1 {
                raw & 0xFFFF_FFFF // 32-bit runtimeOffset; diversity/key dropped
            } else {
                raw & ((1u64 << 43) - 1) // 43-bit target; high8 dropped
            };
            let val = if pointer_format == DYLD_CHAINED_PTR_ARM64E && auth == 0 {
                tgt.wrapping_add(slide) // format 1 unauthenticated: vmaddr
            } else {
                // Formats 9/12 unauthenticated, and every authenticated
                // rebase (any format): target is a vm/runtime offset.
                image_actual.wrapping_add(tgt)
            };
            (nextoff, val)
        }
    }
}

/// Port of `apply_chained()` (`loader.c:170-232`).
///
/// Returns 0 when the image has no `LC_DYLD_CHAINED_FIXUPS` payload
/// (`g_chained_off == 0`), 1 after walking every chain, and -1 on an
/// unsupported `imports_format` (diagnosed on stderr, before any guest
/// memory is written — all imports are resolved up front, as in C).
///
/// # Safety
/// The caller must uphold the loader invariants C relies on:
/// `g_file` points to the mapped file image covering the chained-fixups
/// payload at `g_slice_off + g_chained_off`, `g_slide`/`g_image_actual`
/// describe the mapped guest image, and `resolve_symbol` accepts the
/// NUL-terminated import names referenced from the payload.
pub unsafe fn apply_chained() -> i32 {
    // Snapshot the globals C reads throughout (see module TODO).
    let chained_off = unsafe { g_chained_off };
    if chained_off == 0 {
        return 0;
    }
    let file = unsafe { g_file };
    let slice_off = unsafe { g_slice_off };
    let slide = unsafe { g_slide };
    let image_actual = unsafe { g_image_actual };

    unsafe {
        let base = file.add((slice_off as usize).wrapping_add(chained_off as usize));
        let header = ptr::read_unaligned(base as *const DyldChainedFixupsHeader);
        let starts = base.add(header.starts_offset as usize)
            as *const DyldChainedStartsInImage;

        // ---- imports: resolve every import before writing anything ----
        let mut import_vals: Vec<u64> = Vec::with_capacity(header.imports_count as usize);
        if header.imports_count != 0 {
            for i in 0..header.imports_count {
                let name_ptr: *const c_char;
                let mut iadd: i64 = 0;
                match header.imports_format {
                    DYLD_CHAINED_IMPORT => {
                        let im = ptr::read_unaligned(
                            base.add(header.imports_offset as usize)
                                .add(i as usize * std::mem::size_of::<DyldChainedImport>())
                                as *const DyldChainedImport,
                        );
                        name_ptr = base
                            .add(header.symbols_offset as usize + im.name_offset() as usize)
                            as *const c_char;
                    }
                    DYLD_CHAINED_IMPORT_ADDEND => {
                        let im = ptr::read_unaligned(
                            base.add(header.imports_offset as usize)
                                .add(i as usize * std::mem::size_of::<DyldChainedImportAddend>())
                                as *const DyldChainedImportAddend,
                        );
                        name_ptr = base
                            .add(header.symbols_offset as usize + im.name_offset() as usize)
                            as *const c_char;
                        iadd = i64::from(im.addend);
                    }
                    DYLD_CHAINED_IMPORT_ADDEND64 => {
                        let im = ptr::read_unaligned(
                            base.add(header.imports_offset as usize)
                                .add(
                                    i as usize
                                        * std::mem::size_of::<DyldChainedImportAddend64>(),
                                )
                                as *const DyldChainedImportAddend64,
                        );
                        name_ptr = base
                            .add(header.symbols_offset as usize + im.name_offset() as usize)
                            as *const c_char;
                        iadd = im.addend as i64;
                    }
                    other => {
                        eprintln!("tl-run: unsupported chained imports_format {other}");
                        return -1; // Vec dropped here == C's free(import_vals)
                    }
                }
                let resolved = resolve_symbol(name_ptr) as usize as u64;
                import_vals.push(resolved.wrapping_add(iadd as u64));
            }
        }

        // ---- walk every segment's chains (loader.c:188-230) ----
        let seg_info_offsets =
            ptr::addr_of!((*starts).seg_info_offset).cast::<u32>();
        let seg_count = ptr::read_unaligned(starts).seg_count;
        for s in 0..seg_count {
            let soff = seg_info_offsets.add(s as usize).read_unaligned();
            if soff == 0 {
                continue;
            }
            let seg = (starts as *const u8).add(soff as usize)
                as *const DyldChainedStartsInSegment;
            let seg_header = ptr::read_unaligned(seg);
            let seg_actual = image_actual.wrapping_add(seg_header.segment_offset);
            let page_starts = ptr::addr_of!((*seg).page_start).cast::<u16>();

            for pg in 0..u32::from(seg_header.page_count) {
                let ps = page_starts.add(pg as usize).read_unaligned();
                if ps == DYLD_CHAINED_PTR_START_NONE {
                    continue;
                }
                let mut starts_list = [0u16; MAX_STARTS_PER_PAGE];
                let mut nstarts: usize = 0;
                if ps & DYLD_CHAINED_PTR_START_MULTI != 0 {
                    // Pool follows page_start[page_count]; index is ps&0x7FFF.
                    let cs = page_starts.add(seg_header.page_count as usize);
                    let idx = (ps & 0x7FFF) as usize;
                    for k in 0..MAX_MULTI_SCAN {
                        let v = cs.add(idx + k).read_unaligned();
                        starts_list[nstarts] = v & 0x7FFF;
                        nstarts += 1;
                        if v & DYLD_CHAINED_PTR_START_LAST != 0
                            || nstarts >= MAX_STARTS_PER_PAGE
                        {
                            break;
                        }
                    }
                } else {
                    starts_list[nstarts] = ps;
                    nstarts += 1;
                }

                for si in 0..nstarts {
                    let mut addr = seg_actual
                        .wrapping_add(
                            u64::from(pg).wrapping_mul(u64::from(seg_header.page_size)),
                        )
                        .wrapping_add(u64::from(starts_list[si]));
                    for _guard in 0..MAX_CHAIN_FIXUPS {
                        let raw = rd_mem(addr, 8);
                        let (nextoff, val) = decode_chain_ptr(
                            raw,
                            seg_header.pointer_format,
                            slide,
                            image_actual,
                            header.imports_count,
                            &import_vals,
                        );
                        wr_mem(addr, val, 8);
                        if nextoff == 0 {
                            break;
                        }
                        addr = addr.wrapping_add(nextoff);
                    }
                }
            }
        }
        1
    }
}
