// Slice 48: loader info listing (`info` mode) and imports listing
// (`imports` / `tl-list` mode) for an arm64 Mach-O.
//
// C sources ported:
//   - src/main.c:4-28    info_mode(): file/arch/entry lines, segment
//                        table, "undefined symbols:" section, chained-
//                        fixups imports (formats 1, 2 and 3), and the
//                        LC_LOAD_DYLIB/LC_LOAD_WEAK_DYLIB/LC_REEXPORT_DYLIB
//                        library list; returns 0, or 126 when load_file()
//                        fails (before printing anything).
//   - src/main.c:212-217 the `imports` branch of main(): every undefined
//                        symtab symbol and every resolvable chained-fixups
//                        import printed as "libSystem <name>"; returns 0,
//                        or 126 when load_file() fails.
//   - Types/constants from <mach-o/loader.h>, <mach-o/nlist.h> and
//     <mach-o/fixup-chains.h> (pulled in via src/tl.h), defined locally
//     below: mach_header_64, segment_command_64, nlist_64, load_command,
//     dylib_command/lc_str, dyld_chained_fixups_header and the three
//     dyld_chained_import* entry layouts.
//   - The loader globals, load_file() and sym_name() themselves are NOT
//     ported here (src/loader.c:5-24,27-113; declared in src/tl.h:105-130);
//     they are only declared as extern "C" below, and snapshotted once
//     load_file() has populated them, exactly as info_mode() reads them.
//
// Output formats are preserved byte-for-byte for well-formed files. Two
// C printf idioms need care in Rust and are kept faithful on purpose:
//   - `%#x`/`%#llx` print "0" (no 0x prefix) for zero, whereas Rust's
//     {:#x} prints "0x0"; see c_hex().
//   - `%-16s` left-pads segname to 16 chars; see render_info().
//
// TODO(integration):
//   - Deduplicate the Mach-O types, the loader globals, load_file() and
//     sym_name() with the loader slice(s); each slice defines/declares
//     them locally for now, per instructions. Drop the extern block (and
//     the snapshot step) once a shared loader state exists.
//   - main() dispatch is not ported: argv[0] substring selection
//     ("tl-info"/"tl-list"/"tl-run"), the run/info/imports keywords, and
//     resolve_app_path() (.app bundle resolution, src/main.c:80-99,205-210)
//     stay with the caller, which must pass info_mode()/imports_mode()
//     the already-resolved path, as C main() does. The C signatures take
//     `const char *`; these take &str, so an extern "C" adapter belongs
//     at the integration point.
//   - load_file() prints its own diagnostics to stderr (loader.c); those
//     are not reproduced here. Only its success/failure is observable,
//     mapped to the C 126 return.
//   - Bounds guards where C dereferences unchecked: C reads g_hdr,
//     g_segs[i], the nlist array, the chained-fixups header/imports and
//     each load command's dylib name straight through pointers/offsets
//     into the loaded file. The snapshot below instead skips/stops at
//     out-of-file offsets (and skips null g_hdr/file/segment pointers,
//     clamps g_nsegs to the 64-entry g_segs array). For a file that
//     load_file() accepted with in-range tables this changes nothing;
//     for a corrupt one it truncates a section instead of reading past
//     the allocation. The printed chained "imports" count still comes
//     from the header, even if some later entries are unreadable.
//   - Names are converted with from_utf8_lossy; C printf("%s") emits the
//     raw bytes up to the NUL. Non-UTF-8 segment/symbol/library/import
//     names therefore differ (U+FFFD substitutions). A path containing an
//     interior NUL also fails here (CString::new -> 126) instead of
//     being silently truncated at the NUL as in C.
//   - stdout write errors are ignored (writeln-style), matching C, where
//     the printf() returns are discarded; print!/println! would panic on
//     EPIPE instead.
//   - Quirks deliberately retained (do not "fix" without a separate
//     decision): imports mode has no format-3 (addend64) handling and
//     hardcodes the "libSystem " prefix for both symtab and chained
//     imports; the library list excludes LC_LOAD_UPWARD_DYLIB, which
//     load_file() does record; a load command with cmdsize == 0 is
//     re-read for every remaining ncmds iteration, as in C.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::ptr::addr_of;

/// Exit code both modes return when load_file() fails (C: 126).
pub const LOAD_FAILURE_EXIT_CODE: i32 = 126;

/// LC_LOAD_DYLIB.
pub const LC_LOAD_DYLIB: u32 = 0x0c;
/// LC_LOAD_WEAK_DYLIB (LC_REQ_DYLD | 0x18).
pub const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;
/// LC_REEXPORT_DYLIB (LC_REQ_DYLD | 0x1f).
pub const LC_REEXPORT_DYLIB: u32 = 0x8000_001f;

/// n_type mask selecting the symbol-type bits (N_TYPE).
pub const N_TYPE: u8 = 0x0e;
/// Undefined symbol type (N_UNDF).
pub const N_UNDF: u8 = 0x00;

/// dyld_chained_fixups_header.imports_format values.
pub const DYLD_CHAINED_IMPORT: u32 = 1;
pub const DYLD_CHAINED_IMPORT_ADDEND: u32 = 2;
pub const DYLD_CHAINED_IMPORT_ADDEND64: u32 = 3;

/// Offset of `cmd` within every load command (`struct load_command`).
const LOAD_COMMAND_CMD_OFFSET: usize = 0;
/// Offset of `cmdsize` within every load command.
const LOAD_COMMAND_CMDSIZE_OFFSET: usize = 4;
/// Offset of `dylib.name.offset` (the lc_str) within a dylib_command:
/// cmd(4) + cmdsize(4), then the name union.
const DYLIB_NAME_OFFSET_FIELD: usize = 8;
/// Offset of `n_type` within an nlist_64: after n_strx(4).
const NLIST64_N_TYPE_OFFSET: usize = 4;

// ---------------------------------------------------------------------------
// Local Mach-O types (layouts as in the SDK headers; native little-endian,
// matching the C casts of file bytes on the arm64/x86_64 hosts).
// ---------------------------------------------------------------------------

/// `struct mach_header_64` (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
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

/// `struct load_command` (8 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LoadCommand {
    pub cmd: u32,
    pub cmdsize: u32,
}

/// `struct segment_command_64` (72 bytes). `segname` is a fixed 16-byte
/// field, not necessarily NUL-terminated.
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
    pub maxprot: i32,
    pub initprot: i32,
    pub nsects: u32,
    pub flags: u32,
}

/// `struct nlist_64` (16 bytes); only n_type/n_strx are read here.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NList64 {
    pub n_strx: u32,
    pub n_type: u8,
    pub n_sect: u8,
    pub n_desc: u16,
    pub n_value: u64,
}

/// `union lc_str`: in a file the only used form is the offset form.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LcStr {
    pub offset: u32,
}

/// `struct dylib` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Dylib {
    pub name: LcStr,
    pub timestamp: u32,
    pub current_version: u32,
    pub compatibility_version: u32,
}

/// `struct dylib_command` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DylibCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    pub dylib: Dylib,
}

/// `struct dyld_chained_fixups_header` (7 x u32 = 28 bytes in the SDK;
/// there is no symbols_count field).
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

/// Format 1 entry (4 bytes): bitfields lib_ordinal:8, weak_import:1,
/// name_offset:23, packed little-endian into one u32.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DyldChainedImport {
    pub word: u32,
}

impl DyldChainedImport {
    /// `name_offset` bitfield: bits 31..9.
    pub fn name_offset(&self) -> u32 {
        (self.word >> 9) & 0x7f_ffff
    }
}

/// Format 2 entry (8 bytes): the format-1 word plus an i32 addend.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DyldChainedImportAddend {
    pub word: u32,
    pub addend: i32,
}

impl DyldChainedImportAddend {
    /// Same word layout as format 1: name_offset at bits 31..9.
    pub fn name_offset(&self) -> u32 {
        DyldChainedImport { word: self.word }.name_offset()
    }
}

/// Format 3 entry (16 bytes): bitfields lib_ordinal:16, weak_import:1,
/// reserved:15, name_offset:32 packed into one u64, plus a u64 addend.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DyldChainedImportAddend64 {
    pub word: u64,
    pub addend: u64,
}

impl DyldChainedImportAddend64 {
    /// `name_offset` bitfield: bits 63..32.
    pub fn name_offset(&self) -> u32 {
        (self.word >> 32) as u32
    }
}

const _: () = assert!(std::mem::size_of::<MachHeader64>() == 32);
const _: () = assert!(std::mem::size_of::<LoadCommand>() == 8);
const _: () = assert!(std::mem::size_of::<SegmentCommand64>() == 72);
const _: () = assert!(std::mem::size_of::<NList64>() == 16);
const _: () = assert!(std::mem::size_of::<DylibCommand>() == 24);
const _: () = assert!(std::mem::size_of::<DyldChainedFixupsHeader>() == 28);
const _: () = assert!(std::mem::size_of::<DyldChainedImport>() == 4);
const _: () = assert!(std::mem::size_of::<DyldChainedImportAddend>() == 8);
const _: () = assert!(std::mem::size_of::<DyldChainedImportAddend64>() == 16);

// ---------------------------------------------------------------------------
// Loader state owned by loader.c (declared here, populated by load_file()).
// ---------------------------------------------------------------------------

extern "C" {
    fn load_file(path: *const c_char) -> bool;
    fn sym_name(idx: u32) -> *const c_char;

    static mut g_file: *mut u8;
    static mut g_filesize: usize;
    static mut g_slice_off: u64;
    static mut g_hdr: *const MachHeader64;
    static mut g_segs: [*mut SegmentCommand64; 64];
    static mut g_nsegs: std::os::raw::c_int;
    static mut g_entry_pref: u64;
    static mut g_chained_off: u32;
    static mut g_symoff: u32;
    static mut g_nsyms: u32;
}

// ---------------------------------------------------------------------------
// Snapshot of everything the two listings print, copied out of the C
// globals after a successful load_file() so rendering is safe, pure Rust.
// ---------------------------------------------------------------------------

/// One segment row: `  %-16s vmaddr=%#llx ... initprot=%u nsects=%u`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentInfo {
    /// segname up to the first NUL (or all 16 bytes), lossy UTF-8.
    pub segname: String,
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    /// Printed with %u in C, so the i32 initprot is reinterpreted unsigned.
    pub initprot: u32,
    pub nsects: u32,
}

/// The chained-fixups section of `info`, and the source of the chained
/// half of `imports`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainedFixupsInfo {
    /// Header `imports_count`, printed verbatim by `info`.
    pub imports_count: u32,
    /// Header `imports_format` (1, 2 or 3; anything else resolves nothing).
    pub imports_format: u32,
    /// Resolved import names, in file order. Empty for an unknown
    /// format; truncated at the first unreadable entry otherwise
    /// (see top TODO).
    pub imports: Vec<Option<String>>,
}

/// Everything info_mode()/imports_mode() print for one loaded file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoaderInfo {
    /// The path as passed in (C prints the resolved path it was given).
    pub path: String,
    /// Header cputype as printed by %#x, i.e. the i32 bits as u32.
    pub cputype: u32,
    /// Header cpusubtype as printed by %#x, i.e. the i32 bits as u32.
    pub cpusubtype: u32,
    /// g_entry_pref, printed with %#llx.
    pub entry: u64,
    pub segments: Vec<SegmentInfo>,
    /// Names of symtab entries with (n_type & N_TYPE) == N_UNDF, in order.
    pub undefined_symbols: Vec<String>,
    /// Present iff g_chained_off != 0 and the header is within the file.
    pub chained: Option<ChainedFixupsInfo>,
    /// LC_LOAD_DYLIB / LC_LOAD_WEAK_DYLIB / LC_REEXPORT_DYLIB names, in
    /// load-command order.
    pub libraries: Vec<String>,
}

/// C `(s->n_type & N_TYPE) == N_UNDF`.
pub fn is_undefined(n_type: u8) -> bool {
    n_type & N_TYPE == N_UNDF
}

/// C's library test in info_mode(): LC_LOAD_DYLIB, LC_LOAD_WEAK_DYLIB or
/// LC_REEXPORT_DYLIB (not LC_LOAD_UPWARD_DYLIB).
pub fn is_library_command(cmd: u32) -> bool {
    matches!(cmd, LC_LOAD_DYLIB | LC_LOAD_WEAK_DYLIB | LC_REEXPORT_DYLIB)
}

/// C `%#x`/`%#llx`: 0 prints as "0" with no prefix; anything else gets the
/// lowercase 0x-prefixed hex form.
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_owned()
    } else {
        format!("{v:#x}")
    }
}

fn read_u32_le(file: &[u8], off: usize) -> Option<u32> {
    let b = file.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u64_le(file: &[u8], off: usize) -> Option<u64> {
    let b = file.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

/// The C string at `off` in the file image: bytes up to the first NUL (or
/// the end of the file), lossy UTF-8. None iff `off` starts past the end.
fn c_string_at(file: &[u8], off: usize) -> Option<String> {
    let rest = file.get(off..)?;
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

/// segname[16] as printed by C `%-16s`: up to the first NUL, or all 16
/// bytes when there is none.
fn segname_string(segname: &[u8; 16]) -> String {
    let end = segname.iter().position(|&b| b == 0).unwrap_or(16);
    String::from_utf8_lossy(&segname[..end]).into_owned()
}

/// Load `path` via the C loader and snapshot the globals the listings
/// read. None iff load_file() returns false (callers then return 126
/// having printed nothing, as in C).
fn snapshot_loaded(path: &str) -> Option<LoaderInfo> {
    let c_path = CString::new(path).ok()?;
    if !unsafe { load_file(c_path.as_ptr()) } {
        return None;
    }

    // Copy the globals out before touching any of them.
    let (file_ptr, filesize, slice_off, hdr_ptr, entry, chained_off, symoff, nsyms, nsegs) =
        unsafe {
            (
                addr_of!(g_file).read(),
                addr_of!(g_filesize).read(),
                addr_of!(g_slice_off).read(),
                addr_of!(g_hdr).read(),
                addr_of!(g_entry_pref).read(),
                addr_of!(g_chained_off).read(),
                addr_of!(g_symoff).read(),
                addr_of!(g_nsyms).read(),
                addr_of!(g_nsegs).read(),
            )
        };
    if hdr_ptr.is_null() {
        return None;
    }
    let hdr = unsafe { *hdr_ptr };
    let file: &[u8] = if file_ptr.is_null() {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(file_ptr, filesize) }
    };
    let slice_off = slice_off as usize;

    // Segments: g_segs[0..g_nsegs], capped at the 64-entry C array.
    let seg_ptrs: [*mut SegmentCommand64; 64] = unsafe { addr_of!(g_segs).read() };
    let nsegs = nsegs.clamp(0, 64) as usize;
    let mut segments = Vec::with_capacity(nsegs);
    for i in 0..nsegs {
        let s = seg_ptrs[i];
        if s.is_null() {
            continue;
        }
        let s = unsafe { &*s };
        segments.push(SegmentInfo {
            segname: segname_string(&s.segname),
            vmaddr: s.vmaddr,
            vmsize: s.vmsize,
            fileoff: s.fileoff,
            filesize: s.filesize,
            initprot: s.initprot as u32,
            nsects: s.nsects,
        });
    }

    // Undefined symbols: nlist_64[i].n_type at slice+symoff+i*16, name via
    // the C sym_name() (which bounds-checks the string index itself).
    let mut undefined_symbols = Vec::new();
    for idx in 0..nsyms {
        let Some(off) = slice_off
            .checked_add(symoff as usize)
            .and_then(|o| o.checked_add((idx as usize) * std::mem::size_of::<NList64>()))
        else {
            break;
        };
        let Some(&n_type) = off
            .checked_add(NLIST64_N_TYPE_OFFSET)
            .and_then(|o| file.get(o))
        else {
            break;
        };
        if !is_undefined(n_type) {
            continue;
        }
        let name_ptr = unsafe { sym_name(idx) };
        let name = if name_ptr.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(name_ptr) }
                .to_string_lossy()
                .into_owned()
        };
        undefined_symbols.push(name);
    }

    let chained = if chained_off != 0 {
        snapshot_chained(file, slice_off, chained_off as usize)
    } else {
        None
    };

    Some(LoaderInfo {
        path: path.to_owned(),
        cputype: hdr.cputype as u32,
        cpusubtype: hdr.cpusubtype as u32,
        entry,
        segments,
        undefined_symbols,
        chained,
        libraries: snapshot_libraries(file, slice_off, hdr.ncmds),
    })
}

/// Parse the dyld_chained_fixups_header at `base` and resolve each
/// import's name through the symbols pool. None iff the header itself is
/// not fully within the file.
fn snapshot_chained(file: &[u8], slice_off: usize, chained_off: usize) -> Option<ChainedFixupsInfo> {
    let base = slice_off.checked_add(chained_off)?;
    let header = DyldChainedFixupsHeader {
        fixups_version: read_u32_le(file, base)?,
        starts_offset: read_u32_le(file, base + 4)?,
        imports_offset: read_u32_le(file, base + 8)?,
        symbols_offset: read_u32_le(file, base + 12)?,
        imports_count: read_u32_le(file, base + 16)?,
        imports_format: read_u32_le(file, base + 20)?,
        symbols_format: read_u32_le(file, base + 24)?,
    };
    let symbols_base = base.checked_add(header.symbols_offset as usize)?;

    let mut imports = Vec::new();
    // Unknown format: C leaves nm NULL for every entry and prints none of
    // them, so there is nothing to resolve (and no per-entry allocation
    // for a corrupt imports_count).
    if matches!(
        header.imports_format,
        DYLD_CHAINED_IMPORT | DYLD_CHAINED_IMPORT_ADDEND | DYLD_CHAINED_IMPORT_ADDEND64
    ) {
        for i in 0..header.imports_count {
            // A known format with an unreadable entry: stop here rather
            // than fabricating the remaining names (see top TODO).
            let Some(name) = chained_import_name(file, &header, base, symbols_base, i) else {
                break;
            };
            imports.push(Some(name));
        }
    }

    Some(ChainedFixupsInfo {
        imports_count: header.imports_count,
        imports_format: header.imports_format,
        imports,
    })
}

/// Resolve import `i` exactly as info_mode() does: format 1 entries are
/// 4 bytes, format 2 entries 8 bytes (same leading word), format 3
/// entries 16 bytes; the name is at symbols_offset + name_offset.
/// None when the entry (or its name) is outside the file. Note the C
/// code checks the entry offset implicitly by pointer arithmetic only;
/// sym_name-pool offsets are trusted there, bounds-checked here.
fn chained_import_name(
    file: &[u8],
    header: &DyldChainedFixupsHeader,
    base: usize,
    symbols_base: usize,
    i: u32,
) -> Option<String> {
    let imports_base = base.checked_add(header.imports_offset as usize)?;
    let i = i as usize;
    let name_offset = match header.imports_format {
        DYLD_CHAINED_IMPORT => {
            let entry = DyldChainedImport {
                word: read_u32_le(file, imports_base.checked_add(i * 4)?)?,
            };
            entry.name_offset()
        }
        DYLD_CHAINED_IMPORT_ADDEND => {
            let entry = DyldChainedImportAddend {
                word: read_u32_le(file, imports_base.checked_add(i * 8)?)?,
                addend: 0,
            };
            entry.name_offset()
        }
        DYLD_CHAINED_IMPORT_ADDEND64 => {
            let entry = DyldChainedImportAddend64 {
                word: read_u64_le(file, imports_base.checked_add(i * 16)?)?,
                addend: 0,
            };
            entry.name_offset()
        }
        _ => return None,
    };
    c_string_at(file, symbols_base.checked_add(name_offset as usize)?)
}

/// Walk the load commands from just after the mach_header_64, collecting
/// dylib names for LC_LOAD_DYLIB/LC_LOAD_WEAK_DYLIB/LC_REEXPORT_DYLIB:
/// the name is at (char*)command + dylib.name.offset. Advances by
/// cmdsize unconditionally, as C does (cmdsize == 0 therefore re-reads
/// the same command on the next of the ncmds iterations).
fn snapshot_libraries(file: &[u8], slice_off: usize, ncmds: u32) -> Vec<String> {
    let mut libraries = Vec::new();
    let mut p = match slice_off.checked_add(std::mem::size_of::<MachHeader64>()) {
        Some(p) => p,
        None => return libraries,
    };
    for _ in 0..ncmds {
        let Some(cmd) = read_u32_le(file, p + LOAD_COMMAND_CMD_OFFSET) else {
            break;
        };
        let Some(cmdsize) = read_u32_le(file, p + LOAD_COMMAND_CMDSIZE_OFFSET) else {
            break;
        };
        if is_library_command(cmd) {
            if let Some(name_off) = read_u32_le(file, p + DYLIB_NAME_OFFSET_FIELD) {
                if let Some(at) = p.checked_add(name_off as usize) {
                    if let Some(name) = c_string_at(file, at) {
                        libraries.push(name);
                    }
                }
            }
        }
        match p.checked_add(cmdsize as usize) {
            Some(next) => p = next,
            None => break,
        }
    }
    libraries
}

// ---------------------------------------------------------------------------
// Rendering: the exact printf formats of info_mode() / the imports branch.
// ---------------------------------------------------------------------------

/// The full `info` listing for a snapshot, byte-identical to C
/// info_mode()'s stdout for a well-formed file.
pub fn render_info(info: &LoaderInfo) -> String {
    let mut out = String::new();
    out += &format!("file: {}\n", info.path);
    out += &format!(
        "arch: arm64 (cputype {} subtype {})\n",
        c_hex(u64::from(info.cputype)),
        c_hex(u64::from(info.cpusubtype))
    );
    out += &format!("entry: {}\n", c_hex(info.entry));
    for s in &info.segments {
        out += &format!(
            "  {:<16} vmaddr={} vmsize={} fileoff={} filesize={} initprot={} nsects={}\n",
            s.segname,
            c_hex(s.vmaddr),
            c_hex(s.vmsize),
            c_hex(s.fileoff),
            c_hex(s.filesize),
            s.initprot,
            s.nsects
        );
    }
    out += "undefined symbols:\n";
    for name in &info.undefined_symbols {
        out += &format!("  {name}\n");
    }
    if let Some(chained) = &info.chained {
        out += &format!("chained fixups: {} imports\n", chained.imports_count);
        for name in &chained.imports {
            if let Some(name) = name {
                out += &format!("  import {name}\n");
            }
        }
    }
    for name in &info.libraries {
        out += &format!("library: {name}\n");
    }
    out
}

/// The `imports` listing: undefined symtab symbols, then chained imports
/// resolved under formats 1 and 2 only (the C imports branch has no
/// format-3 case), each prefixed with the hardcoded "libSystem ".
pub fn render_imports(info: &LoaderInfo) -> String {
    let mut out = String::new();
    for name in &info.undefined_symbols {
        out += &format!("libSystem {name}\n");
    }
    if let Some(chained) = &info.chained {
        if matches!(
            chained.imports_format,
            DYLD_CHAINED_IMPORT | DYLD_CHAINED_IMPORT_ADDEND
        ) {
            for name in &chained.imports {
                if let Some(name) = name {
                    out += &format!("libSystem {name}\n");
                }
            }
        }
    }
    out
}

/// Write `text` to stdout, ignoring errors as C ignores printf's return.
fn emit(text: &str) {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
}

/// C `info_mode(path)`: 126 (printing nothing) if load_file() fails,
/// otherwise the info listing on stdout and 0.
pub fn info_mode(path: &str) -> i32 {
    match snapshot_loaded(path) {
        Some(info) => {
            emit(&render_info(&info));
            0
        }
        None => LOAD_FAILURE_EXIT_CODE,
    }
}

/// The `imports` branch of C main(): 126 (printing nothing) if
/// load_file() fails, otherwise the imports listing on stdout and 0.
pub fn imports_mode(path: &str) -> i32 {
    match snapshot_loaded(path) {
        Some(info) => {
            emit(&render_imports(&info));
            0
        }
        None => LOAD_FAILURE_EXIT_CODE,
    }
}
