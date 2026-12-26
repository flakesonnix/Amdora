// Ported from C sources:
//   TranslationLayer/src/loader.c:234-251 — `apply_indirect_fallback()`:
//     indirect-symbol-table walk binding pointer/stub slots via the symtab.
//   TranslationLayer/src/loader.c:19-24 — `sym_name()` (indirect index ->
//     symbol name), ported as `IndirectCtx::sym_name`.
//   TranslationLayer/src/loader.c:383-394 — caller `apply_image_binds()`:
//     `if (!applied) apply_indirect_fallback();`, i.e. the fallback runs
//     only when no chained fixups and no classic regular bind stream were
//     applied; see `needs_indirect_fallback`.
//   TranslationLayer/src/tl.h:104-130 — loader globals (`g_file`,
//     `g_slide`, `g_sections`, `g_indirect_off`, ...) mirrored locally.
//   <mach-o/loader.h> — `struct section_64`, `SECTION_TYPE`,
//     `S_NON_LAZY_SYMBOL_POINTERS`, `S_LAZY_SYMBOL_POINTERS`,
//     `S_SYMBOL_STUBS` (values 0x6/0x7/0x8).
//
// TODOs (verify before changing behaviour — C semantics preserved,
// quirks included):
// - Deduplicate the local `Section64`, `IndirectCtx`, and `sym_name`
//   with the shared loader state when slices are integrated. The safe
//   core is `apply_indirect_fallback_with`; `apply_indirect_fallback`
//   is a thin wrapper over the C globals, kept for drop-in parity.
// - C casts unchecked pointers into `g_file` (indirect table, 16-byte
//   `nlist_64` stride, string table) assuming little-endian layout,
//   alignment, in-bounds offsets, and NUL termination inside
//   `g_file`. The safe core bounds-checks, reads little-endian, and
//   truncates unterminated names at the string-table end; this only
//   deviates where C would read out of bounds (undefined behaviour).
// - Stub sections (`S_SYMBOL_STUBS`) still call `resolve_symbol` for
//   every non-empty name and then discard the result — no slot is
//   written; the C comment says the stub's GOT slot is handled by its
//   own section. Resolution order/side effects are preserved.
// - Pointer slot addresses use `j * 8`, not `j * entsz` (identical for
//   the pointer sections it writes, where `entsz == 8`; stubs are
//   never written). The indirect index `(reserved1 as u64 + j) as u32`
//   preserves the C `uint32_t` truncation on overflow.
// - The C-globals wrapper copies each name into a `CString` to call
//   `resolve_symbol`; C passes an in-place NUL-terminated pointer
//   into the file buffer. Names here contain no interior NUL by
//   construction (they end at the first NUL).
// - `needs_indirect_fallback` mirrors `applied` in `apply_image_binds`:
//   set only by a successful chained-fixup pass or a non-empty regular
//   bind stream. Rebase/weak/lazy streams do not set it, so the
//   fallback still runs after them (and may overwrite their slots);
//   bind errors return before the fallback in the C caller, which
//   remains the caller's responsibility.

use std::ffi::{c_char, c_int, c_void, CString};

/// `SECTION_TYPE` mask in `section_64.flags`.
pub const SECTION_TYPE: u32 = 0x0000_00FF;
/// `S_NON_LAZY_SYMBOL_POINTERS`.
pub const S_NON_LAZY_SYMBOL_POINTERS: u32 = 0x6;
/// `S_LAZY_SYMBOL_POINTERS`.
pub const S_LAZY_SYMBOL_POINTERS: u32 = 0x7;
/// `S_SYMBOL_STUBS`.
pub const S_SYMBOL_STUBS: u32 = 0x8;
/// Default stub size used when `reserved2 == 0` (C literal `12`).
pub const DEFAULT_STUB_ENTRY_SIZE: u64 = 12;
/// Entry size of symbol-pointer sections (C literal `8`).
pub const POINTER_ENTRY_SIZE: u64 = 8;
/// Size of one `nlist_64` entry; `sym_name` reads `n_strx` at stride 16.
pub const NLIST64_SIZE: u64 = 16;

/// Local mirror of Mach-O `struct section_64` (`<mach-o/loader.h>`),
/// layout-compatible via `#[repr(C)]`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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
    /// First indirect-symbol-table index for this section.
    pub reserved1: u32,
    /// Stub byte size for `S_SYMBOL_STUBS`, 0 meaning the default 12.
    pub reserved2: u32,
    pub reserved3: u32,
}

/// The section types `apply_indirect_fallback` walks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndirectSectionKind {
    NonLazySymbolPointers,
    LazySymbolPointers,
    SymbolStubs,
}

impl IndirectSectionKind {
    /// Classifies `section.flags & SECTION_TYPE`; `None` for sections
    /// the C loop skips.
    pub const fn from_flags(flags: u32) -> Option<Self> {
        Some(match flags & SECTION_TYPE {
            S_NON_LAZY_SYMBOL_POINTERS => Self::NonLazySymbolPointers,
            S_LAZY_SYMBOL_POINTERS => Self::LazySymbolPointers,
            S_SYMBOL_STUBS => Self::SymbolStubs,
            _ => return None,
        })
    }

    /// C `entsz`: `reserved2` (or 12 if zero) for stubs, else 8.
    pub const fn entry_size(self, reserved2: u32) -> u64 {
        match self {
            Self::SymbolStubs => {
                if reserved2 != 0 {
                    reserved2 as u64
                } else {
                    DEFAULT_STUB_ENTRY_SIZE
                }
            }
            Self::NonLazySymbolPointers | Self::LazySymbolPointers => POINTER_ENTRY_SIZE,
        }
    }
}

/// Whether the indirect fallback must run, mirroring
/// `if (!applied) apply_indirect_fallback();` in `apply_image_binds`.
///
/// `chained_applied` is a successful `apply_chained()` pass;
/// `classic_bind_applied` is a non-empty regular bind stream applied
/// without error. Rebase/weak/lazy streams deliberately do not count.
pub const fn needs_indirect_fallback(
    chained_applied: bool,
    classic_bind_applied: bool,
) -> bool {
    !chained_applied && !classic_bind_applied
}

/// Guest address of pointer slot `j`: C `s->addr + g_slide + j * 8`
/// (wrapping `u64` arithmetic, as in C).
pub fn pointer_slot_addr(section_addr: u64, slide: u64, j: u64) -> u64 {
    section_addr
        .wrapping_add(slide)
        .wrapping_add(j.wrapping_mul(8))
}

fn read_u32_le(file: &[u8], offset: u64) -> Option<u32> {
    let start = usize::try_from(offset).ok()?;
    let bytes = file.get(start..start.checked_add(4)?)?;
    let arr: [u8; 4] = bytes.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

/// Read-only view of the loader globals the fallback reads
/// (`g_file`, `g_slice_off`, `g_symoff`/`g_nsyms`/`g_stroff`/`g_strsize`,
/// `g_indirect_off`/`g_nindirect`, `g_slide`), mirroring C names.
#[derive(Debug, Clone, Copy)]
pub struct IndirectCtx<'a> {
    /// Whole file buffer (`g_file`/`g_filesize`).
    pub file: &'a [u8],
    /// Offset of the Mach-O slice in `file` (`g_slice_off`).
    pub slice_off: u64,
    /// Symbol-table file offset (`g_symoff`).
    pub symoff: u32,
    /// Number of `nlist_64` entries (`g_nsyms`).
    pub nsyms: u32,
    /// String-table file offset (`g_stroff`).
    pub stroff: u32,
    /// String-table size in bytes (`g_strsize`).
    pub strsize: u32,
    /// Indirect symbol table file offset (`g_indirect_off`).
    pub indirect_off: u32,
    /// Number of indirect symbols (`g_nindirect`).
    pub nindirect: u32,
    /// Guest slide added to preferred section addresses (`g_slide`).
    pub slide: u64,
}

impl<'a> IndirectCtx<'a> {
    /// Indirect-table entry `idx`, i.e. `ind[idx]` in C, or `None` if
    /// the read would leave `file`. Callers check `idx < nindirect`,
    /// as the C loop does.
    pub fn indirect_entry(&self, idx: u32) -> Option<u32> {
        let offset = self
            .slice_off
            .checked_add(self.indirect_off as u64)?
            .checked_add((idx as u64).checked_mul(4)?)?;
        read_u32_le(self.file, offset)
    }

    /// Port of `sym_name(idx)`: the name of symbol `idx`, or an empty
    /// slice where C returns `""` (`idx >= nsyms`, `n_strx >= strsize`,
    /// or an empty string). The returned bytes exclude the NUL.
    pub fn sym_name(&self, idx: u32) -> &'a [u8] {
        if idx >= self.nsyms {
            return &[];
        }
        let Some(entry_off) = self
            .slice_off
            .checked_add(self.symoff as u64)
            .and_then(|base| (idx as u64).checked_mul(NLIST64_SIZE).and_then(|amt| base.checked_add(amt)))
        else {
            return &[];
        };
        // `n_strx` is the first field of `nlist_64`.
        let Some(strx) = read_u32_le(self.file, entry_off) else {
            return &[];
        };
        if strx >= self.strsize {
            return &[];
        }
        let Some(str_off) = self
            .slice_off
            .checked_add(self.stroff as u64)
            .and_then(|base| base.checked_add(strx as u64))
        else {
            return &[];
        };
        let table_end = self
            .slice_off
            .checked_add(self.stroff as u64)
            .and_then(|base| base.checked_add(self.strsize as u64))
            .unwrap_or(u64::MAX);
        let Ok(start) = usize::try_from(str_off) else {
            return &[];
        };
        let end = usize::try_from(table_end.min(self.file.len() as u64)).unwrap_or(usize::MAX);
        if start >= end {
            return &[];
        }
        let hay = &self.file[start..end];
        let len = hay.iter().position(|&b| b == 0).unwrap_or(hay.len());
        &hay[..len]
    }
}

/// The fallback walk, with resolution and guest-memory writes injected:
/// `resolve` maps a symbol name (no NUL) to its address, as
/// `(uint64_t)(uintptr_t)resolve_symbol(name)` in C; `write` is
/// `wr_mem(addr, value, 8)`. Returns the number of pointer slots
/// written (C returns nothing; stub resolutions are not counted).
///
/// No-op when `indirect_off == 0 || nsyms == 0`, exactly as in C.
pub fn apply_indirect_fallback_with<FResolve, FWrite>(
    ctx: &IndirectCtx<'_>,
    sections: &[Section64],
    mut resolve: FResolve,
    mut write: FWrite,
) -> usize
where
    FResolve: FnMut(&[u8]) -> u64,
    FWrite: FnMut(u64, u64),
{
    if ctx.indirect_off == 0 || ctx.nsyms == 0 {
        return 0;
    }
    let mut written = 0usize;
    for section in sections {
        let Some(kind) = IndirectSectionKind::from_flags(section.flags) else {
            continue;
        };
        let entsz = kind.entry_size(section.reserved2);
        // Unreachable given `entry_size` (stubs fall back to 12, pointers
        // are 8), but the C guard is preserved.
        if entsz == 0 {
            continue;
        }
        let mut j: u64 = 0;
        while j.checked_mul(entsz).is_some_and(|off| off < section.size) {
            // C: `uint32_t idx = s->reserved1 + j;` (u64 sum, truncated).
            let idx = (section.reserved1 as u64).wrapping_add(j) as u32;
            if idx < ctx.nindirect {
                if let Some(sym_idx) = ctx.indirect_entry(idx) {
                    let name = ctx.sym_name(sym_idx);
                    if !name.is_empty() {
                        let fn_addr = resolve(name);
                        // Stubs resolve but are never written: the GOT
                        // slot is bound via its own (pointer) section.
                        if kind != IndirectSectionKind::SymbolStubs {
                            let addr =
                                pointer_slot_addr(section.addr, ctx.slide, j);
                            write(addr, fn_addr);
                            written += 1;
                        }
                    }
                }
            }
            j += 1;
        }
    }
    written
}

// C globals and helpers owned by other loader/hostcall code.
extern "C" {
    static mut g_file: *mut u8;
    static mut g_filesize: usize;
    static mut g_slice_off: u64;
    static mut g_slide: u64;
    static mut g_nsyms: u32;
    static mut g_symoff: u32;
    static mut g_stroff: u32;
    static mut g_strsize: u32;
    static mut g_indirect_off: u32;
    static mut g_nindirect: u32;
    static mut g_sections: [*mut Section64; 1024];
    static mut g_nsections: c_int;
    fn resolve_symbol(name: *const c_char) -> *mut c_void;
    fn wr_mem(addr: u64, value: u64, size: c_int);
}

/// Drop-in port of C `apply_indirect_fallback()` over the C loader
/// globals. Like the C original it assumes the globals describe a
/// loaded image and is not safe to race with other loader mutation;
/// prefer `apply_indirect_fallback_with` when integrating.
pub fn apply_indirect_fallback() {
    let file_ptr = unsafe { g_file };
    if file_ptr.is_null() {
        return;
    }
    let file = unsafe { std::slice::from_raw_parts(file_ptr, g_filesize) };
    let ctx = IndirectCtx {
        file,
        slice_off: unsafe { g_slice_off },
        symoff: unsafe { g_symoff },
        nsyms: unsafe { g_nsyms },
        stroff: unsafe { g_stroff },
        strsize: unsafe { g_strsize },
        indirect_off: unsafe { g_indirect_off },
        nindirect: unsafe { g_nindirect },
        slide: unsafe { g_slide },
    };
    if ctx.indirect_off == 0 || ctx.nsyms == 0 {
        return;
    }
    let nsections = unsafe { g_nsections }.clamp(0, 1024) as usize;
    let mut sections = Vec::with_capacity(nsections);
    for i in 0..nsections {
        let ptr = unsafe { g_sections[i] };
        if !ptr.is_null() {
            sections.push(unsafe { *ptr });
        }
    }
    let _ = apply_indirect_fallback_with(
        &ctx,
        &sections,
        |name: &[u8]| -> u64 {
            match CString::new(name) {
                Ok(c_name) => {
                    let fn_ptr = unsafe { resolve_symbol(c_name.as_ptr()) };
                    fn_ptr as usize as u64
                }
                Err(_) => 0,
            }
        },
        |addr: u64, value: u64| unsafe {
            wr_mem(addr, value, 8);
        },
    );
}
