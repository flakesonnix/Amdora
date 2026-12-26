// Ported from C sources:
// - `TranslationLayer/src/loader.c:13-17` — globals `g_symoff`, `g_nsyms`,
//   `g_stroff`, `g_strsize`, `g_indirect_off`, `g_nindirect`, and the
//   section registry `g_sections[1024]` / `g_nsections` (declared in
//   `TranslationLayer/src/tl.h:112-114`).
// - `TranslationLayer/src/loader.c:19-24` — `sym_name(idx)`.
// - `TranslationLayer/src/loader.c:52-53` — the symtab / indirect /
//   section-count zeroing at the start of `load_file` (see `reset`).
// - `TranslationLayer/src/loader.c:64` — `LC_SEGMENT_64` section registry
//   population from the segment's trailing `section_64` array.
// - `TranslationLayer/src/loader.c:76` — `LC_SYMTAB` handling.
// - `TranslationLayer/src/loader.c:77` — `LC_DYSYMTAB` handling, indirect
//   table fields only (`indirectsymoff` / `nindirectsyms`).
// - On-disk layouts from `<mach-o/loader.h>` / `<mach-o/nlist.h>` (pulled
//   in by `tl.h`): `segment_command_64` (72 bytes), `section_64` (80),
//   `symtab_command` (24), `dysymtab_command` (indirect fields at byte
//   offsets 56/60), `nlist_64` (16, `n_strx` first). Only the fields this
//   slice reads are named; the rest is padding to keep offsets honest.
//
// TODOs (verify before changing behaviour — C semantics are preserved as
// written, quirks included):
// - Integrate: replace this slice-local `LoaderSymtab` with the shared
//   loader state (`tl.h:105-114`); every slice currently defines its own
//   copies of the globals and they must be deduplicated. The C snapshot /
//   restore machinery (`LoaderSnap`, `loader.c:395-432`) is not ported here.
// - Hardening vs C: `sym_name` reads `n_strx` and the name string by raw
//   pointer arithmetic with no `g_filesize` check and no check that a NUL
//   exists before the end of the buffer (or of the string table), and the
//   load-command handlers cast `lc` without checking `cmdsize`. The Rust
//   versions bounds-/overflow-check every read and return `""` / register
//   nothing on truncation. Observable difference only where C is UB.
// - `sym_name` returns `&str` (UTF-8 validated, non-UTF-8 becomes `""`);
//   C returns a `const char*` to possibly non-UTF-8 bytes, unbounded by
//   `strsize` past its start check. Use `sym_name_bytes` if the host symbol
//   resolver needs the raw bytes. Note the `strx < g_strsize` test is
//   strict in C, so `strx == g_strsize` also yields `""` (preserved).
// - Section registry: C stores `struct section_64*` aliasing the file
//   buffer. Rust stores owned copies decoded from the load-command bytes.
//   Equivalent while the file buffer is never mutated (the C loader never
//   writes it); switch to offsets/references if that stops being true.
// - `handle_load_command` covers only `LC_SEGMENT_64` sections,
//   `LC_SYMTAB`, and `LC_DYSYMTAB`. The neighbouring `g_segs` registration
//   and `g_image_pref_base` derivation (`loader.c:63,65`), the
//   `p += lc->cmdsize` walk, and *when* `reset` is called (`loader.c:52-53`,
//   after fat-slice selection) belong to the `load_file` slice.
// - `apply_indirect_fallback` (`loader.c:234-251`) is not ported: it needs
//   `resolve_symbol` / `wr_mem` and section-type dispatch from other
//   slices. Its guards (early return when `!g_indirect_off || !g_nsyms`,
//   skip `idx >= g_nindirect`, skip empty name) must be kept at that call
//   site; `indirect_symbol` / `indirect_sym_name` here do only the table
//   lookup. Its `reserved1 + j` index computation truncates to `uint32_t`
//   in C; `indirect_sym_name_for_section_slot` uses `checked_add` instead.
// - Duplicate `LC_SYMTAB` / `LC_DYSYMTAB` commands: C assigns
//   unconditionally, so the last one wins (preserved). No `cmdsize`
//   validation is done in C (preserved as truncation-to-no-op here).
// - Endianness: C casts pointers on a little-endian host reading a
//   little-endian thin slice. Rust decodes little-endian explicitly, so
//   results agree on LE hosts and stay correct in principle elsewhere.
// - No `extern "C"` declarations are needed: the C paths in this slice
//   make no libc calls (pure pointer reads), so this is `std`-only. If an
//   integrated version reads the C globals directly, declare them here as
//   `extern "C" { static mut g_file: *mut u8; /* ... */ }` instead of
//   taking the borrowed file slice.

/// `LC_SYMTAB` (`<mach-o/loader.h>`).
pub const LC_SYMTAB: u32 = 0x2;
/// `LC_DYSYMTAB` (`<mach-o/loader.h>`).
pub const LC_DYSYMTAB: u32 = 0xb;
/// `LC_SEGMENT_64` (`<mach-o/loader.h>`).
pub const LC_SEGMENT_64: u32 = 0x19;

/// Capacity of the C section registry, `g_sections[1024]` (`loader.c:15`).
pub const MAX_SECTIONS: usize = 1024;

/// On-disk size of `struct segment_command_64`.
pub const SEGMENT_COMMAND_64_SIZE: usize = 72;
/// On-disk size of `struct section_64`.
pub const SECTION_64_SIZE: usize = 80;
/// On-disk size of `struct symtab_command`.
pub const SYMTAB_COMMAND_SIZE: usize = 24;
/// On-disk size of `struct dysymtab_command`.
pub const DYSYMTAB_COMMAND_SIZE: usize = 80;
/// On-disk size of `struct nlist_64`; `sym_name` strides by this (`idx*16`).
pub const NLIST_64_SIZE: usize = 16;

fn rd_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let b = bytes.get(off..off + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn rd_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let b = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn rd_u64_le(bytes: &[u8], off: usize) -> Option<u64> {
    let b = bytes.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn copy16(bytes: &[u8], off: usize) -> Option<[u8; 16]> {
    let b = bytes.get(off..off + 16)?;
    let mut out = [0u8; 16];
    out.copy_from_slice(b);
    Some(out)
}

/// Minimal `struct load_command`: the dispatch key for the handlers here.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LoadCommand {
    pub cmd: u32,
    pub cmdsize: u32,
}

/// `struct segment_command_64`, layout-identical to `<mach-o/loader.h>`.
/// Only `nsects` is read by this slice (plus `cmd`/`cmdsize` for dispatch);
/// the remaining fields keep the 72-byte size and the trailing
/// `section_64` array offset correct.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SegmentCommand64 {
    pub cmd: u32,
    pub cmdsize: u32,
    pub segname: [u8; 16],
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub maxprot: i32,
    pub initprot: i32,
    pub nsects: u32,
    pub flags: u32,
}

impl SegmentCommand64 {
    /// Decodes the 72-byte header from the start of a load command.
    pub fn from_load_command_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < SEGMENT_COMMAND_64_SIZE {
            return None;
        }
        Some(Self {
            cmd: rd_u32_le(bytes, 0)?,
            cmdsize: rd_u32_le(bytes, 4)?,
            segname: copy16(bytes, 8)?,
            vmaddr: rd_u64_le(bytes, 24)?,
            vmsize: rd_u64_le(bytes, 32)?,
            fileoff: rd_u64_le(bytes, 40)?,
            filesize: rd_u64_le(bytes, 48)?,
            maxprot: rd_u32_le(bytes, 56)? as i32,
            initprot: rd_u32_le(bytes, 60)? as i32,
            nsects: rd_u32_le(bytes, 64)?,
            flags: rd_u32_le(bytes, 68)?,
        })
    }
}

/// `struct section_64`, layout-identical to `<mach-o/loader.h>`.
/// `reserved1` is the indirect-symbol-table index base for symbol-pointer
/// and stub sections (consumed by `apply_indirect_fallback`, `loader.c:244`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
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

impl Section64 {
    /// Decodes one 80-byte section header from the start of `bytes`.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < SECTION_64_SIZE {
            return None;
        }
        Some(Self {
            sectname: copy16(bytes, 0)?,
            segname: copy16(bytes, 16)?,
            addr: rd_u64_le(bytes, 32)?,
            size: rd_u64_le(bytes, 40)?,
            offset: rd_u32_le(bytes, 48)?,
            align: rd_u32_le(bytes, 52)?,
            reloff: rd_u32_le(bytes, 56)?,
            nreloc: rd_u32_le(bytes, 60)?,
            flags: rd_u32_le(bytes, 64)?,
            reserved1: rd_u32_le(bytes, 68)?,
            reserved2: rd_u32_le(bytes, 72)?,
            reserved3: rd_u32_le(bytes, 76)?,
        })
    }
}

/// `struct symtab_command` (`loader.c:76` reads exactly these four fields).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SymtabCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    pub symoff: u32,
    pub nsyms: u32,
    pub stroff: u32,
    pub strsize: u32,
}

impl SymtabCommand {
    pub fn from_load_command_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < SYMTAB_COMMAND_SIZE {
            return None;
        }
        Some(Self {
            cmd: rd_u32_le(bytes, 0)?,
            cmdsize: rd_u32_le(bytes, 4)?,
            symoff: rd_u32_le(bytes, 8)?,
            nsyms: rd_u32_le(bytes, 12)?,
            stroff: rd_u32_le(bytes, 16)?,
            strsize: rd_u32_le(bytes, 20)?,
        })
    }
}

/// `struct dysymtab_command`, trimmed to the fields this slice reads.
/// `indirectsymoff` lies at byte offset 56 and `nindirectsyms` at 60,
/// after the twelve `u32` fields (`ilocalsym` .. `nextrefsyms`) that the
/// C loader ignores; the trailing four (`extreloff` .. `nlocrel`) likewise.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DysymtabCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    /// `ilocalsym` ..= `nextrefsyms`, unused by `loader.c:77`.
    pub skipped_before_indirect: [u32; 12],
    pub indirectsymoff: u32,
    pub nindirectsyms: u32,
    /// `extreloff` ..= `nlocrel`, unused by `loader.c:77`.
    pub skipped_after_indirect: [u32; 4],
}

impl DysymtabCommand {
    pub fn from_load_command_bytes(bytes: &[u8]) -> Option<Self> {
        // Only up to `nindirectsyms` (offset 64) is ever read.
        if bytes.len() < 64 {
            return None;
        }
        let mut skipped_before_indirect = [0u32; 12];
        for (i, slot) in skipped_before_indirect.iter_mut().enumerate() {
            *slot = rd_u32_le(bytes, 8 + i * 4)?;
        }
        let mut skipped_after_indirect = [0u32; 4];
        for (i, slot) in skipped_after_indirect.iter_mut().enumerate() {
            // Trailing fields are absent from a minimally-sized command;
            // leave them zero rather than failing the decode.
            if let Some(v) = rd_u32_le(bytes, 64 + i * 4) {
                *slot = v;
            }
        }
        Some(Self {
            cmd: rd_u32_le(bytes, 0)?,
            cmdsize: rd_u32_le(bytes, 4)?,
            skipped_before_indirect,
            indirectsymoff: rd_u32_le(bytes, 56)?,
            nindirectsyms: rd_u32_le(bytes, 60)?,
            skipped_after_indirect,
        })
    }
}

/// `struct nlist_64` (`<mach-o/nlist.h>`). `sym_name` reads only `n_strx`,
/// the first field, at a stride of `NLIST_64_SIZE` bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Nlist64 {
    pub n_strx: u32,
    pub n_type: u8,
    pub n_sect: u8,
    pub n_desc: u16,
    pub n_value: u64,
}

impl Nlist64 {
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < NLIST_64_SIZE {
            return None;
        }
        Some(Self {
            n_strx: rd_u32_le(bytes, 0)?,
            n_type: *bytes.get(4)?,
            n_sect: *bytes.get(5)?,
            n_desc: rd_u16_le(bytes, 6)?,
            n_value: rd_u64_le(bytes, 8)?,
        })
    }
}

const _: () = assert!(std::mem::size_of::<LoadCommand>() == 8);
const _: () = assert!(std::mem::size_of::<SegmentCommand64>() == SEGMENT_COMMAND_64_SIZE);
const _: () = assert!(std::mem::size_of::<Section64>() == SECTION_64_SIZE);
const _: () = assert!(std::mem::size_of::<SymtabCommand>() == SYMTAB_COMMAND_SIZE);
const _: () = assert!(std::mem::size_of::<DysymtabCommand>() == DYSYMTAB_COMMAND_SIZE);
const _: () = assert!(std::mem::size_of::<Nlist64>() == NLIST_64_SIZE);
const _: () = assert!(std::mem::offset_of!(DysymtabCommand, indirectsymoff) == 56);
const _: () = assert!(std::mem::offset_of!(DysymtabCommand, nindirectsyms) == 60);
const _: () = assert!(std::mem::offset_of!(SegmentCommand64, nsects) == 64);

/// Loader state for this slice: the slice of `loader.c:13-15` globals,
/// borrowing the file buffer (`g_file`) and Mach-O slice offset
/// (`g_slice_off`) that `load_file` establishes before the command walk.
/// `symoff`/`stroff`/`indirect_off` are slice-relative file offsets, as in C.
#[derive(Debug, Clone)]
pub struct LoaderSymtab<'a> {
    file: &'a [u8],
    slice_off: u64,
    /// `g_symoff` — from `LC_SYMTAB` (`loader.c:76`).
    pub symoff: u32,
    /// `g_nsyms` — from `LC_SYMTAB`.
    pub nsyms: u32,
    /// `g_stroff` — from `LC_SYMTAB`.
    pub stroff: u32,
    /// `g_strsize` — from `LC_SYMTAB`.
    pub strsize: u32,
    /// `g_indirect_off` — `indirectsymoff` from `LC_DYSYMTAB` (`loader.c:77`).
    pub indirect_off: u32,
    /// `g_nindirect` — `nindirectsyms` from `LC_DYSYMTAB`.
    pub nindirect: u32,
    /// `g_sections[0..g_nsections]`, as owned copies (see module TODOs);
    /// registration order is load-command order, then section order.
    sections: Vec<Section64>,
}

impl<'a> LoaderSymtab<'a> {
    /// Zeroed state over `file`, mirroring the globals after `load_file`
    /// has set `g_file`/`g_slice_off` and applied the resets at
    /// `loader.c:52-53`.
    pub fn new(file: &'a [u8], slice_off: u64) -> Self {
        Self {
            file,
            slice_off,
            symoff: 0,
            nsyms: 0,
            stroff: 0,
            strsize: 0,
            indirect_off: 0,
            nindirect: 0,
            sections: Vec::new(),
        }
    }

    pub fn file(&self) -> &'a [u8] {
        self.file
    }

    pub fn slice_off(&self) -> u64 {
        self.slice_off
    }

    /// The registered sections, in registration order.
    pub fn sections(&self) -> &[Section64] {
        &self.sections
    }

    /// `g_nsections` as a count.
    pub fn nsections(&self) -> usize {
        self.sections.len()
    }

    /// `loader.c:52-53`: zeroes the symtab and indirect fields and empties
    /// the section registry. Called by `load_file` before the command walk;
    /// the borrowed file and slice offset are *not* touched.
    pub fn reset(&mut self) {
        self.symoff = 0;
        self.nsyms = 0;
        self.stroff = 0;
        self.strsize = 0;
        self.indirect_off = 0;
        self.nindirect = 0;
        self.sections.clear();
    }

    /// `loader.c:76` (`LC_SYMTAB`): unconditional assignment, last wins.
    pub fn apply_symtab_command(&mut self, cmd: &SymtabCommand) {
        self.symoff = cmd.symoff;
        self.nsyms = cmd.nsyms;
        self.stroff = cmd.stroff;
        self.strsize = cmd.strsize;
    }

    /// `loader.c:77` (`LC_DYSYMTAB`): only the indirect table fields are
    /// taken; every other `dysymtab_command` field is ignored by the C
    /// loader. Unconditional assignment, last wins.
    pub fn apply_dysymtab_command(&mut self, cmd: &DysymtabCommand) {
        self.indirect_off = cmd.indirectsymoff;
        self.nindirect = cmd.nindirectsyms;
    }

    /// `loader.c:64` section registry population for one segment whose
    /// sections have already been decoded into `sections`:
    ///
    /// ```c
    /// if (g_nsections + sg->nsects <= 1024)
    ///     for (s = 0; s < sg->nsects; s++) g_sections[g_nsections++] = ...;
    /// ```
    ///
    /// All-or-nothing per segment: if this segment's sections would push
    /// the registry past `MAX_SECTIONS`, none of them are registered (a
    /// later, smaller segment may still fit). Returns `true` iff exactly
    /// `seg.nsects` sections were appended; a `sections` slice shorter
    /// than `seg.nsects` also registers nothing (C would read whatever
    /// bytes followed the segment in the file).
    pub fn register_segment_sections(
        &mut self,
        seg: &SegmentCommand64,
        sections: &[Section64],
    ) -> bool {
        let nsects = seg.nsects as usize;
        if self.sections.len() + nsects > MAX_SECTIONS || sections.len() < nsects {
            return false;
        }
        self.sections.extend_from_slice(&sections[..nsects]);
        true
    }

    /// `loader.c:64` from raw load-command bytes: reads `nsects` from the
    /// `segment_command_64` header and decodes the trailing `section_64`
    /// array at `p + sizeof(*sg) + s * sizeof(struct section_64)`.
    /// Registers nothing (and returns `false`) if the command bytes are
    /// truncated before the last claimed section.
    pub fn register_segment_command(&mut self, seg_bytes: &[u8]) -> bool {
        let Some(seg) = SegmentCommand64::from_load_command_bytes(seg_bytes) else {
            return false;
        };
        let nsects = seg.nsects as usize;
        // Capacity gate first (mirrors the C condition), which also bounds
        // the allocation below by MAX_SECTIONS.
        if self.sections.len() + nsects > MAX_SECTIONS {
            return false;
        }
        let Some(sections_end) = SEGMENT_COMMAND_64_SIZE
            .checked_add(nsects.saturating_mul(SECTION_64_SIZE))
        else {
            return false;
        };
        if seg_bytes.len() < sections_end {
            return false;
        }
        let mut decoded = Vec::with_capacity(nsects);
        for s in 0..nsects {
            let off = SEGMENT_COMMAND_64_SIZE + s * SECTION_64_SIZE;
            let Some(section) = Section64::from_bytes(&seg_bytes[off..]) else {
                return false;
            };
            decoded.push(section);
        }
        self.register_segment_sections(&seg, &decoded)
    }

    /// Dispatches one load command the way the `loader.c:60-93` switch
    /// does for the three commands in this slice; all other commands are
    /// ignored. Returns `true` iff the command was handled (for
    /// `LC_SEGMENT_64`, iff its sections were registered — see
    /// `register_segment_command`). Advancing by `cmdsize` is the caller's
    /// loop, as in C.
    pub fn handle_load_command(&mut self, cmd_bytes: &[u8]) -> bool {
        let Some(cmd) = rd_u32_le(cmd_bytes, 0) else {
            return false;
        };
        match cmd {
            LC_SEGMENT_64 => self.register_segment_command(cmd_bytes),
            LC_SYMTAB => match SymtabCommand::from_load_command_bytes(cmd_bytes) {
                Some(symtab) => {
                    self.apply_symtab_command(&symtab);
                    true
                }
                None => false,
            },
            LC_DYSYMTAB => match DysymtabCommand::from_load_command_bytes(cmd_bytes) {
                Some(dysymtab) => {
                    self.apply_dysymtab_command(&dysymtab);
                    true
                }
                None => false,
            },
            _ => false,
        }
    }

    /// Decodes symbol-table entry `idx` (`nlist_64` at
    /// `g_file + g_slice_off + g_symoff + idx*16`). `None` if `idx` is not
    /// a valid symbol index or the entry lies outside the file buffer.
    pub fn nlist_at(&self, idx: u32) -> Option<Nlist64> {
        if idx >= self.nsyms {
            return None;
        }
        let off = self
            .slice_off
            .checked_add(u64::from(self.symoff))?
            .checked_add(u64::from(idx).checked_mul(NLIST_64_SIZE as u64)?)?;
        let off: usize = off.try_into().ok()?;
        Nlist64::from_bytes(self.file.get(off..)?)
    }

    /// Port of `sym_name(idx)` (`loader.c:19-24`), returning the raw bytes
    /// of the NUL-terminated name:
    ///
    /// ```c
    /// if (idx >= g_nsyms) return "";
    /// strx = *(uint32_t*)(g_file + g_slice_off + g_symoff + idx*16);
    /// if (strx < g_strsize) return g_file + g_slice_off + g_stroff + strx;
    /// return "";
    /// ```
    ///
    /// The strict `strx < strsize` test and the `""` sentinel are preserved.
    /// Unlike C, the scan for the terminating NUL is bounded by the file
    /// buffer (and the string table entry must lie inside it).
    pub fn sym_name_bytes(&self, idx: u32) -> &'a [u8] {
        let Some(nlist) = self.nlist_at(idx) else {
            return b"";
        };
        let strx = nlist.n_strx;
        if strx >= self.strsize {
            return b"";
        }
        let Some(start) = self
            .slice_off
            .checked_add(u64::from(self.stroff))
            .and_then(|base| base.checked_add(u64::from(strx)))
            .and_then(|off| usize::try_from(off).ok())
        else {
            return b"";
        };
        let file: &'a [u8] = self.file;
        let Some(bytes) = file.get(start..) else {
            return b"";
        };
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        &bytes[..end]
    }

    /// `sym_name` as a `&str`; invalid indices, out-of-range `strx`, and
    /// non-UTF-8 names all yield `""`, as the C sentinel does.
    pub fn sym_name(&self, idx: u32) -> &str {
        std::str::from_utf8(self.sym_name_bytes(idx)).unwrap_or("")
    }

    /// Indirect symbol table entry `idx`: the `uint32_t` symbol index at
    /// `g_slice_off + g_indirect_off + idx*4`. `None` if `idx >= nindirect`
    /// or the entry lies outside the file buffer. (The sole C caller's
    /// additional guards — early return on `!g_indirect_off || !g_nsyms`,
    /// and skipping empty names — live in `apply_indirect_fallback`, a
    /// separate slice; see the module TODOs.)
    pub fn indirect_symbol(&self, idx: u32) -> Option<u32> {
        if idx >= self.nindirect {
            return None;
        }
        let off = self
            .slice_off
            .checked_add(u64::from(self.indirect_off))?
            .checked_add(u64::from(idx).checked_mul(4)?)?;
        let off: usize = off.try_into().ok()?;
        rd_u32_le(self.file, off)
    }

    /// Name of indirect entry `idx`, i.e.
    /// `sym_name(indirect_symbol(idx))` as in `loader.c:245`. `""` when
    /// the indirect index or the resulting symbol index is out of range.
    pub fn indirect_sym_name(&self, idx: u32) -> &str {
        match self.indirect_symbol(idx) {
            Some(sym_idx) => self.sym_name(sym_idx),
            None => "",
        }
    }

    /// Name for slot `slot` of a symbol-pointer / stub `section`, via its
    /// `reserved1` indirect-table base (`loader.c:244`:
    /// `idx = s->reserved1 + j`). `""` on index overflow or out-of-range
    /// indirect/symbol index.
    pub fn indirect_sym_name_for_section_slot(&self, section: &Section64, slot: u32) -> &str {
        let Some(idx) = section.reserved1.checked_add(slot) else {
            return "";
        };
        self.indirect_sym_name(idx)
    }
}

impl Default for LoaderSymtab<'_> {
    fn default() -> Self {
        Self::new(&[], 0)
    }
}
