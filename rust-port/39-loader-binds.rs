//! Slice 39 — `loader.c`: classic dyld bind/rebase opcode streams.
//!
//! C sources ported:
//! - `src/loader.c:116-120` — `uleb`
//! - `src/loader.c:121-125` — `sleb` (sign-extended LEB, used for the
//!   bind `SET_ADDEND_SLEB` operand; see the addend notes below)
//! - `src/loader.c:126-168` — `apply_bind_stream(off, size, is_rebase)`,
//!   both the bind arm (opcodes 0x0-0xC) and the rebase arm (0x0-0x8)
//! - Globals read by that function: `g_file` / `g_slice_off`
//!   (`loader.c:5-6`), `g_segs` / `g_nsegs` (`loader.c:8`), `g_slide`
//!   (`loader.c:9`); also declared in `src/tl.h:105-109`.
//! - Externs called by that function: `resolve_symbol` (`tl.h:80`),
//!   `wr_mem` / `rd_mem` (`tl.h:54-55`).
//! - `struct segment_command_64` (`<mach-o/loader.h>`, included via
//!   `tl.h:18`), mirrored locally as [`SegmentCommand64`]; only its
//!   `vmaddr` field is read here.
//!
//! Return convention preserved from C: `1` on success (including a
//! rebase `DONE` encountered mid-stream), `-1` on an unsupported opcode.
//!
//! TODOs (verify before changing behaviour — C semantics are preserved
//! as written, quirks included):
//! - Replace the local `SegmentCommand64` and the `extern` globals with
//!   the shared loader-state definitions once all slices are integrated;
//!   every slice currently defines its own copies and they must be
//!   deduplicated. The globals themselves are owned by the `load_file`
//!   slice, not by this one.
//! - No bounds checking: C computes `g_file + g_slice_off + off` and
//!   walks `size` bytes without ever consulting `g_filesize`, and
//!   dereferences `g_segs[imm]` without a null check. This port keeps
//!   that assumption (the stream slice and the segment pointers must be
//!   valid); a null `g_file` with `size > 0` is UB in both versions.
//!   A zero `size` is short-circuited to `return 1`, matching the C
//!   `while (p < end)` loop never being entered.
//! - `SET_SYMBOL_TRAILING_FLAGS_IMM` is opcode `0x40`: the high nibble
//!   (4) selects the opcode and the low nibble (`imm`) carries trailing
//!   flags (e.g. the weak-import flag). C ignores `imm` entirely and
//!   this port does the same; confirm whether weak-import symbols need
//!   distinct handling (today they resolve exactly like strong ones).
//! - The symbol buffer is C's fixed `char sym[512]`: names are truncated
//!   to 511 bytes (the full name is still consumed from the stream).
//!   `sym` is also never reset between records, so a bind stream that
//!   omits `SET_SYMBOL` reuses the previous symbol, as a lazy stream's
//!   records separated by `DONE` may rely on.
//! - Dylib selection is ignored, as in C: `SET_DYLIB_ORDINAL_IMM` (0x10),
//!   `SET_DYLIB_ORDINAL_ULEB` (0x20, operand consumed and discarded) and
//!   `SET_DYLIB_SPECIAL_IMM` (0x30) are all no-ops, and `resolve_symbol`
//!   is library-agnostic. `SET_TYPE_IMM` (bind 0x50 / rebase 0x10) is
//!   likewise a no-op in both streams: every bind/rebase writes a full
//!   8-byte pointer, so text32/text64/thumb bind types are not handled.
//! - Bind `DONE` (0x00) does *not* stop the stream: it is the separator
//!   between lazy-bind records, and `sym` / `addend` / `segaddr` /
//!   `offset` all carry over it unreset (only `SET_SEGMENT_AND_OFFSET_ULEB`
//!   and the `DO_BIND*` advances move `offset`). Rebase `DONE` (0x00)
//!   instead returns `1` immediately, discarding the rest of the stream.
//! - Addend handling: `SET_ADDEND_SLEB` (0x60) stores the sign-extended
//!   SLEB128 into `addend` and, as in C, it is never reset (it persists
//!   across successive binds and across lazy `DONE` separators until the
//!   next `SET_ADDEND_SLEB`). Each `DO_BIND*` writes
//!   `(uint64_t)(uintptr_t)fn + addend`, i.e. wrapping `u64` addition of
//!   the sign-extended value, so negative addends wrap below the symbol
//!   address. `resolve_symbol` is re-called for every single bind,
//!   including each iteration of `DO_BIND_ULEB_TIMES_SKIPPING_ULEB`.
//! - `sleb` sign extension follows C exactly: `sh` counts *all* bits
//!   consumed including the final byte, and the result is sign-extended
//!   from bit `sh` iff `sh < 64` and the final byte has `0x40` set. On a
//!   truncated stream the last byte read (or `b == 0` if none was) drives
//!   the sign decision, so a truncated addend is still "sign-extended"
//!   from whatever partial bits were seen. `0x40` on a non-final byte is
//!   ordinary payload.
//! - Shifts of 64 or more are UB in the C loops; in Rust they are given
//!   a defined value via `wrapping_shl` (shift count masked), which only
//!   matters for malformed streams with >9-byte LEBs. Decide whether the
//!   integrator prefers saturation/zeroing there instead.
//! - An out-of-range segment index in `SET_SEGMENT_AND_OFFSET_ULEB`
//!   (bind 0x70 / rebase 0x20) sets `segaddr = 0` rather than erroring,
//!   so subsequent binds write at the raw `offset`. Preserved as-is.
//! - Threaded binds (bind opcode 0xD and above) are unsupported: the C
//!   prints a diagnostic and returns `-1`. The diagnostic text is
//!   reproduced via `eprintln!` (same wording, same stderr destination);
//!   writes already applied earlier in the stream are *not* rolled back,
//!   in either version.
//! - `g_slide` is read live: binds snapshot it into `segaddr` at
//!   `SET_SEGMENT_AND_OFFSET_ULEB` time, while every rebase re-reads it
//!   when computing `rd_mem(loc, 8) + g_slide` (wrapping).

use std::os::raw::{c_char, c_void};
use std::slice;

/// C `char sym[512]` buffer size (`loader.c:128`).
const SYM_BUF_SIZE: usize = 512;
/// Bytes of a symbol name retained: `sizeof(sym) - 1` (`loader.c:137`).
const SYM_MAX_LEN: usize = SYM_BUF_SIZE - 1;

/// Local mirror of `struct segment_command_64` from `<mach-o/loader.h>`.
/// Layout-compatible (`#[repr(C)]`, 72 bytes); only `vmaddr` is read by
/// this slice. Replace with the shared definition when integrating.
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
    pub maxprot: i32,
    pub initprot: i32,
    pub nsects: u32,
    pub flags: u32,
}

extern "C" {
    /// `void *resolve_symbol(const char *sym)` (`tl.h:80`).
    fn resolve_symbol(sym: *const c_char) -> *mut c_void;
    /// `uint64_t rd_mem(uint64_t addr, int size)` (`tl.h:54`).
    fn rd_mem(addr: u64, size: i32) -> u64;
    /// `void wr_mem(uint64_t addr, uint64_t v, int size)` (`tl.h:55`).
    fn wr_mem(addr: u64, v: u64, size: i32);

    /// `unsigned char *g_file` (`loader.c:5`).
    static mut g_file: *mut u8;
    /// `uint64_t g_slice_off` (`loader.c:6`).
    static mut g_slice_off: u64;
    /// `struct segment_command_64 *g_segs[64]` (`loader.c:8`).
    static mut g_segs: [*mut SegmentCommand64; 64];
    /// `int g_nsegs` (`loader.c:8`).
    static mut g_nsegs: i32;
    /// `uint64_t g_slide` (`loader.c:9`).
    static mut g_slide: u64;
}

/// Port of the C `uleb` (`loader.c:116-120`): unsigned LEB128 from
/// `stream[*pos..]`, advancing `*pos` past the last byte read.
///
/// On a truncated stream (continuation bit still set at the end, or no
/// bytes at all) the bits accumulated so far are returned and `*pos`
/// sits at `stream.len()`, exactly as in C. A shift of 64 or more is UB
/// in C; here `wrapping_shl` masks the count (see module TODO).
pub fn uleb(stream: &[u8], pos: &mut usize) -> u64 {
    let mut r: u64 = 0;
    let mut sh: u32 = 0;
    while *pos < stream.len() {
        let b = stream[*pos];
        *pos += 1;
        r |= ((b & 0x7F) as u64).wrapping_shl(sh);
        if b & 0x80 == 0 {
            break;
        }
        sh = sh.wrapping_add(7);
    }
    r
}

/// Port of the C `sleb` (`loader.c:121-125`): signed LEB128 from
/// `stream[*pos..]`, advancing `*pos` past the last byte read.
///
/// Sign extension mirrors C precisely: `sh` is incremented *before* the
/// continuation check, so after the final byte it equals the total
/// number of payload bits; if `sh < 64` and the final byte read had the
/// `0x40` sign bit set, all bits at or above `sh` are filled with 1s.
/// If no byte was read, `b` stays 0 and the result is 0. Shifts of 64
/// or more are UB in C; here `wrapping_shl` masks the count (see TODO).
pub fn sleb(stream: &[u8], pos: &mut usize) -> i64 {
    let mut r: u64 = 0;
    let mut sh: u32 = 0;
    let mut b: u8 = 0;
    while *pos < stream.len() {
        b = stream[*pos];
        *pos += 1;
        r |= ((b & 0x7F) as u64).wrapping_shl(sh);
        sh = sh.wrapping_add(7);
        if b & 0x80 == 0 {
            break;
        }
    }
    if sh < 64 && b & 0x40 != 0 {
        (r | (!0u64).wrapping_shl(sh)) as i64
    } else {
        r as i64
    }
}

/// Segment base for `SET_SEGMENT_AND_OFFSET_ULEB`, as in C
/// (`loader.c:140`, `loader.c:157`): `segaddr` starts at 0 and is only
/// set to `g_segs[imm]->vmaddr + g_slide` when `imm < g_nsegs`.
fn segment_base(imm: u8) -> u64 {
    if (imm as i32) < unsafe { g_nsegs } {
        // SAFETY: assumed non-null for `imm < g_nsegs`, as in C (see TODO).
        unsafe { (*g_segs[imm as usize]).vmaddr.wrapping_add(g_slide) }
    } else {
        0
    }
}

/// One `DO_BIND*` write, as in C (`loader.c:142-145`):
/// `wr_mem(segaddr + offset, (uint64_t)(uintptr_t)resolve_symbol(sym) + addend, 8)`.
/// The addend (sign-extended by [`sleb`]) is added with wrapping `u64`
/// arithmetic, so a negative addend wraps below the resolved address.
fn do_bind(segaddr: u64, offset: u64, sym: *const c_char, addend: i64) {
    let value = (unsafe { resolve_symbol(sym) } as u64).wrapping_add(addend as u64);
    unsafe { wr_mem(segaddr.wrapping_add(offset), value, 8) };
}

/// One rebase write, as in C (`loader.c:160-163`):
/// `wr_mem(loc, rd_mem(loc, 8) + g_slide, 8)` with wrapping arithmetic
/// and `g_slide` re-read for every location.
fn do_rebase(segaddr: u64, offset: u64) {
    let loc = segaddr.wrapping_add(offset);
    let value = unsafe { rd_mem(loc, 8) }.wrapping_add(unsafe { g_slide });
    unsafe { wr_mem(loc, value, 8) };
}

/// Bind-stream opcodes (high nibble of the opcode byte); the low nibble
/// is the immediate. Numbering follows dyld's `BIND_OPCODE_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindOpcode {
    /// `0x00`: end of a regular stream / separator between lazy records.
    /// In C this does *not* stop the loop (state carries over).
    Done,
    /// `0x10`: dylib ordinal from `imm`. Ignored in C.
    SetDylibOrdinalImm,
    /// `0x20`: dylib ordinal from a following ULEB. Consumed, ignored.
    SetDylibOrdinalUleb,
    /// `0x30`: special dylib ordinal from `imm`. Ignored in C.
    SetDylibSpecialImm,
    /// `0x40`: symbol name follows as a NUL-terminated string; `imm`
    /// holds trailing flags, which C ignores (see module TODO).
    SetSymbolTrailingFlagsImm,
    /// `0x50`: bind type from `imm`. Ignored in C (pointer assumed).
    SetTypeImm,
    /// `0x60`: addend from a following SLEB128.
    SetAddendSleb,
    /// `0x70`: segment index from `imm`, offset from a following ULEB.
    SetSegmentAndOffsetUleb,
    /// `0x80`: advance `offset` by a following ULEB.
    AddAddrUleb,
    /// `0x90`: bind at `segaddr + offset`, then `offset += 8`.
    DoBind,
    /// `0xA0`: bind, then `offset += ULEB + 8`.
    DoBindAddAddrUleb,
    /// `0xB0`: bind, then `offset += imm * 8 + 8`.
    DoBindAddAddrImmScaled,
    /// `0xC0`: bind `ULEB` times, stepping `ULEB2 + 8` each time.
    DoBindUlebTimesSkippingUleb,
}

impl BindOpcode {
    fn from_opcode(opc: u8) -> Option<Self> {
        Some(match opc {
            0x0 => Self::Done,
            0x1 => Self::SetDylibOrdinalImm,
            0x2 => Self::SetDylibOrdinalUleb,
            0x3 => Self::SetDylibSpecialImm,
            0x4 => Self::SetSymbolTrailingFlagsImm,
            0x5 => Self::SetTypeImm,
            0x6 => Self::SetAddendSleb,
            0x7 => Self::SetSegmentAndOffsetUleb,
            0x8 => Self::AddAddrUleb,
            0x9 => Self::DoBind,
            0xA => Self::DoBindAddAddrUleb,
            0xB => Self::DoBindAddAddrImmScaled,
            0xC => Self::DoBindUlebTimesSkippingUleb,
            _ => return None,
        })
    }
}

/// Rebase-stream opcodes (high nibble of the opcode byte); the low nibble
/// is the immediate. Numbering follows dyld's `REBASE_OPCODE_*`, which
/// differs from the bind numbering above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebaseOpcode {
    /// `0x00`: end of stream. In C this returns success immediately.
    Done,
    /// `0x10`: rebase type from `imm`. Ignored in C.
    SetTypeImm,
    /// `0x20`: segment index from `imm`, offset from a following ULEB.
    SetSegmentAndOffsetUleb,
    /// `0x30`: advance `offset` by a following ULEB.
    AddAddrUleb,
    /// `0x40`: advance `offset` by `imm * 8` (no write, no `+8`).
    DoRebaseAddAddrImmScaled,
    /// `0x50`: rebase `imm` consecutive locations.
    DoRebaseImmTimes,
    /// `0x60`: rebase `ULEB` consecutive locations.
    DoRebaseUlebTimes,
    /// `0x70`: rebase one location, then `offset += ULEB + 8`.
    DoRebaseAddAddrUleb,
    /// `0x80`: rebase `ULEB` times, stepping `ULEB2 + 8` each time.
    DoRebaseUlebTimesSkippingUleb,
}

impl RebaseOpcode {
    fn from_opcode(opc: u8) -> Option<Self> {
        Some(match opc {
            0x0 => Self::Done,
            0x1 => Self::SetTypeImm,
            0x2 => Self::SetSegmentAndOffsetUleb,
            0x3 => Self::AddAddrUleb,
            0x4 => Self::DoRebaseAddAddrImmScaled,
            0x5 => Self::DoRebaseImmTimes,
            0x6 => Self::DoRebaseUlebTimes,
            0x7 => Self::DoRebaseAddAddrUleb,
            0x8 => Self::DoRebaseUlebTimesSkippingUleb,
            _ => return None,
        })
    }
}

/// Port of `apply_bind_stream` (`loader.c:126-168`).
///
/// Interprets the classic dyld opcode stream at
/// `g_file + g_slice_off + off` for `size` bytes. With `is_rebase` set
/// the rebase opcode numbering is used; otherwise the bind numbering.
///
/// Returns `1` on success, `-1` on an unsupported opcode (after printing
/// the C diagnostic to stderr), matching the C `int` result. All offset
/// and address arithmetic wraps mod 2^64, as C `uint64_t` does.
pub fn apply_bind_stream(off: u32, size: u32, is_rebase: bool) -> i32 {
    if size == 0 {
        // C: the `while (p < end)` loop is never entered; both arms
        // fall through to `return 1`.
        return 1;
    }
    let base = (unsafe { g_slice_off }).wrapping_add(off as u64) as usize;
    // SAFETY: as in C, the caller guarantees `g_file` is a live buffer
    // covering `[g_slice_off + off, +size)`; no length check is made
    // against `g_filesize` (see module TODO).
    let stream: &[u8] =
        unsafe { slice::from_raw_parts((unsafe { g_file }).wrapping_add(base), size as usize) };

    let mut pos: usize = 0;
    // C: `char sym[512] = {0}` — zero-filled, persists across all binds.
    let mut sym = [0u8; SYM_BUF_SIZE];
    let mut segaddr: u64 = 0;
    let mut offset: u64 = 0;
    let mut addend: i64 = 0;

    if !is_rebase {
        while pos < stream.len() {
            let op = stream[pos];
            pos += 1;
            let opc = op >> 4;
            let imm = op & 0xF;
            let Some(bind_op) = BindOpcode::from_opcode(opc) else {
                eprintln!(
                    "tl-run: unsupported bind opcode {opc} (threaded binds not supported)"
                );
                return -1;
            };
            match bind_op {
                BindOpcode::Done => {} // lazy-record separator; keep scanning
                BindOpcode::SetDylibOrdinalImm => {}
                BindOpcode::SetDylibOrdinalUleb => {
                    let _ = uleb(stream, &mut pos);
                }
                BindOpcode::SetDylibSpecialImm => {}
                BindOpcode::SetSymbolTrailingFlagsImm => {
                    // C: copy the NUL-terminated name, truncating to
                    // `sizeof(sym) - 1`, then skip the NUL if present.
                    // `imm` (trailing flags) is ignored.
                    let start = pos;
                    while pos < stream.len() && stream[pos] != 0 {
                        pos += 1;
                    }
                    let len = (pos - start).min(SYM_MAX_LEN);
                    sym[..len].copy_from_slice(&stream[start..start + len]);
                    sym[len] = 0;
                    if pos < stream.len() {
                        pos += 1;
                    }
                }
                BindOpcode::SetTypeImm => {} // pointer assumed
                BindOpcode::SetAddendSleb => {
                    addend = sleb(stream, &mut pos);
                }
                BindOpcode::SetSegmentAndOffsetUleb => {
                    let offv = uleb(stream, &mut pos);
                    segaddr = segment_base(imm);
                    offset = offv;
                }
                BindOpcode::AddAddrUleb => {
                    let adv = uleb(stream, &mut pos);
                    offset = offset.wrapping_add(adv);
                }
                BindOpcode::DoBind => {
                    do_bind(segaddr, offset, sym.as_ptr().cast::<c_char>(), addend);
                    offset = offset.wrapping_add(8);
                }
                BindOpcode::DoBindAddAddrUleb => {
                    let adv = uleb(stream, &mut pos);
                    do_bind(segaddr, offset, sym.as_ptr().cast::<c_char>(), addend);
                    offset = offset.wrapping_add(adv).wrapping_add(8);
                }
                BindOpcode::DoBindAddAddrImmScaled => {
                    do_bind(segaddr, offset, sym.as_ptr().cast::<c_char>(), addend);
                    offset = offset
                        .wrapping_add((imm as u64).wrapping_mul(8))
                        .wrapping_add(8);
                }
                BindOpcode::DoBindUlebTimesSkippingUleb => {
                    let cnt = uleb(stream, &mut pos);
                    let skip = uleb(stream, &mut pos);
                    for _ in 0..cnt {
                        do_bind(segaddr, offset, sym.as_ptr().cast::<c_char>(), addend);
                        offset = offset.wrapping_add(skip).wrapping_add(8);
                    }
                }
            }
        }
        return 1;
    }

    // Rebase stream (different opcode numbering, no symbol/addend state).
    while pos < stream.len() {
        let op = stream[pos];
        pos += 1;
        let opc = op >> 4;
        let imm = op & 0xF;
        let Some(rebase_op) = RebaseOpcode::from_opcode(opc) else {
            eprintln!("tl-run: unsupported rebase opcode {opc}");
            return -1;
        };
        match rebase_op {
            RebaseOpcode::Done => return 1,
            RebaseOpcode::SetTypeImm => {}
            RebaseOpcode::SetSegmentAndOffsetUleb => {
                let offv = uleb(stream, &mut pos);
                segaddr = segment_base(imm);
                offset = offv;
            }
            RebaseOpcode::AddAddrUleb => {
                let adv = uleb(stream, &mut pos);
                offset = offset.wrapping_add(adv);
            }
            RebaseOpcode::DoRebaseAddAddrImmScaled => {
                offset = offset.wrapping_add((imm as u64).wrapping_mul(8));
            }
            RebaseOpcode::DoRebaseImmTimes => {
                for _ in 0..imm {
                    do_rebase(segaddr, offset);
                    offset = offset.wrapping_add(8);
                }
            }
            RebaseOpcode::DoRebaseUlebTimes => {
                let cnt = uleb(stream, &mut pos);
                for _ in 0..cnt {
                    do_rebase(segaddr, offset);
                    offset = offset.wrapping_add(8);
                }
            }
            RebaseOpcode::DoRebaseAddAddrUleb => {
                let adv = uleb(stream, &mut pos);
                do_rebase(segaddr, offset);
                offset = offset.wrapping_add(adv).wrapping_add(8);
            }
            RebaseOpcode::DoRebaseUlebTimesSkippingUleb => {
                let cnt = uleb(stream, &mut pos);
                let skip = uleb(stream, &mut pos);
                for _ in 0..cnt {
                    do_rebase(segaddr, offset);
                    offset = offset.wrapping_add(skip).wrapping_add(8);
                }
            }
        }
    }
    1
}
