//! Slice 36 — `loader.c`: Mach-O loading (`load_file`).
//!
//! C sources ported:
//! - `src/loader.c:5-18` — loader globals (`g_file` … `g_dep_inits`).
//! - `src/loader.c:19-25` — `sym_name`, `prot_of` (immediately adjacent
//!   helpers over those globals; used by the bind/indirect code in later
//!   loader slices).
//! - `src/loader.c:27-113` — `load_file`: fat/thin slicing (first arm64
//!   slice), header checks, the load-command walk populating the globals
//!   (segments, sections, symtab/strtab, indirect symbols, dyld chained /
//!   bind / weak / lazy / rebase offsets, exports trie, rpaths, libs list,
//!   `LC_ROUTINES_64` init), then the second-pass `LC_MAIN` / `LC_THREAD`
//!   entry capture and the `__text` fallback.
//! - `src/tl.h:93-94` — `g_libs` / `g_nlibs` and `g_libhandles` (storage
//!   owned by `hostcall.c` in C; defined locally here, see TODOs).
//!
//! Mach-O constants are the standard `mach-o/*` values, restated locally;
//! the structs below carry only the fields this loader reads (plus the
//! fields later loader slices need in the segment/section layouts, e.g.
//! `fileoff`/`filesize`/`initprot`). All parsing is bounds-checked byte
//! reads over the file buffer; the stored segment/section pointers still
//! point into that (leaked, `malloc`-owned) buffer, exactly as in C, so
//! the snapshot code in later slices keeps working unchanged.
//!
//! TODOs (C semantics preserved as written, quirks included):
//! - Deduplicate the globals with the other slices: in C `g_libs` /
//!   `g_nlibs` / `g_libhandles` live in `hostcall.c`, everything else in
//!   `loader.c`. This file defines its own copies; the integrator must
//!   pick a single owner per global (and decide on locking — C has none).
//! - `g_nlibs` is NOT reset by `load_file` (only appended to, capped at
//!   32); dependency loading relies on snapshot save/restore to truncate
//!   it. `g_nrpaths` IS reset, its old `strdup`s leaking. Both preserved.
//! - Fat handling unconditionally byte-swaps `nfat_arch`, `cputype` and
//!   `offset` (C `OSSwapInt32` on a little-endian host), whichever of
//!   `FAT_MAGIC`/`FAT_CIGAM` matched — so a byte-swapped fat header would
//!   be misread. Preserved. Fat64 (`FAT_MAGIC_64`) is not recognised:
//!   it falls into the "not a Mach-O" branch. Cputype subtype is ignored;
//!   the first arm64 slice wins.
//! - The cputype check masks off the ABI64 bit (`& 0xFFFFFF == 12`), so a
//!   32-bit ARM header with a 64-bit magic would pass it. Preserved.
//! - First-pass `LC_MAIN` is a dead assignment (`g_segs[0] ? 0 : 0`) and
//!   the first-pass `LC_THREAD`/`LC_UNIXTHREAD` loop breaks on its first
//!   iteration doing nothing; only the observable effects (entry = 0 for
//!   `LC_MAIN`, nothing for threads) are ported. Real entry capture is
//!   the second pass: `LC_MAIN` overwrites unconditionally (using
//!   `g_image_pref_base`, the first non-`__PAGEZERO` segment with a
//!   nonzero `vmsize` and nonzero `vmaddr`), while a thread command only
//!   fills the entry when it is still zero — so command order matters.
//! - Where C simply dereferences (`malloc` failure, files < 4 bytes,
//!   truncated headers/commands, unterminated `strdup` strings, section
//!   tables running past the buffer), this port returns `false`, stops
//!   the walk, or truncates at the buffer end instead of reading out of
//!   bounds. Observable behaviour on well-formed inputs is unchanged.
//! - `g_file` is never freed (each load leaks the previous buffer); the
//!   dependency-image snapshots in `loader.c` depend on old buffers
//!   staying alive. The `malloc`/`strdup` ownership is preserved so C
//!   `free()` on these pointers remains valid after integration.
//! - Early returns before the reset block at `loader.c:48` (bad magic,
//!   no arm64 slice, wrong cpu) leave the globals stale, as in C.

use std::ffi::{c_char, c_int, c_long, c_void, CStr};
use std::io::Write;
use std::ptr;

/// `FAT_MAGIC` / `FAT_CIGAM` as read natively (`u32`) from the file head.
pub const FAT_MAGIC: u32 = 0xCAFE_BABE;
pub const FAT_CIGAM: u32 = 0xBEBA_FECA;
/// `MH_MAGIC_64`.
pub const MH_MAGIC_64: u32 = 0xFEED_FACF;
/// `CPU_TYPE_ARM` and the ABI64 bit composing `CPU_TYPE_ARM64`.
pub const CPU_TYPE_ARM: u32 = 12;
pub const CPU_ARCH_ABI64: u32 = 0x0100_0000;
pub const CPU_TYPE_ARM64: u32 = CPU_TYPE_ARM | CPU_ARCH_ABI64;

pub const LC_REQ_DYLD: u32 = 0x8000_0000;
pub const LC_SYMTAB: u32 = 0x2;
pub const LC_THREAD: u32 = 0x4;
pub const LC_UNIXTHREAD: u32 = 0x5;
pub const LC_DYSYMTAB: u32 = 0xB;
pub const LC_LOAD_DYLIB: u32 = 0xC;
pub const LC_LOAD_WEAK_DYLIB: u32 = 0x18 | LC_REQ_DYLD;
pub const LC_SEGMENT_64: u32 = 0x19;
pub const LC_ROUTINES_64: u32 = 0x1A;
pub const LC_RPATH: u32 = 0x1C | LC_REQ_DYLD;
pub const LC_REEXPORT_DYLIB: u32 = 0x1F | LC_REQ_DYLD;
pub const LC_DYLD_INFO: u32 = 0x22;
pub const LC_DYLD_INFO_ONLY: u32 = 0x22 | LC_REQ_DYLD;
pub const LC_LOAD_UPWARD_DYLIB: u32 = 0x23 | LC_REQ_DYLD;
pub const LC_MAIN: u32 = 0x28 | LC_REQ_DYLD;
pub const LC_DYLD_EXPORTS_TRIE: u32 = 0x33 | LC_REQ_DYLD;
pub const LC_DYLD_CHAINED_FIXUPS: u32 = 0x34 | LC_REQ_DYLD;

/// `VM_PROT_*` bits accepted by `prot_of` in C.
pub const VM_PROT_READ: u32 = 0x01;
pub const VM_PROT_WRITE: u32 = 0x02;
pub const VM_PROT_EXECUTE: u32 = 0x04;
/// `PROT_*` values `prot_of` returns.
pub const PROT_READ: c_int = 0x01;
pub const PROT_WRITE: c_int = 0x02;
pub const PROT_EXEC: c_int = 0x04;

/// `LC_STR` (`struct lc_str`): a byte offset from the load command start.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LcStr {
    pub offset: u32,
}

/// `struct mach_header_64` (32 bytes). `load_file` reads `magic`,
/// `cputype` and `ncmds`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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

/// `struct fat_header` (8 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FatHeader {
    pub magic: u32,
    pub nfat_arch: u32,
}

/// `struct fat_arch` (20 bytes); fields are big-endian in the file.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FatArch {
    pub cputype: i32,
    pub cpusubtype: i32,
    pub offset: u32,
    pub size: u32,
    pub align: u32,
}

/// `struct load_command` (8 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoadCommand {
    pub cmd: u32,
    pub cmdsize: u32,
}

/// `struct segment_command_64` (72 bytes). `load_file` reads `segname`,
/// `vmaddr`, `vmsize`, `nsects`; the rest is for the mapping slices.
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
    pub maxprot: i32,
    pub initprot: i32,
    pub nsects: u32,
    pub flags: u32,
}

/// `struct section_64` (80 bytes). `load_file` reads `sectname` and
/// `addr` (the `__text` fallback); the rest is for later slices.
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
    pub reserved1: u32,
    pub reserved2: u32,
    pub reserved3: u32,
}

/// `struct entry_point_command` (`LC_MAIN`): `entryoff` is relative to
/// the image base (`__TEXT` vmaddr in practice).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryPointCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    pub entryoff: u64,
    pub stacksize: u64,
}

/// `struct linkedit_data_command`: `LC_DYLD_CHAINED_FIXUPS`,
/// `LC_DYLD_EXPORTS_TRIE`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkeditDataCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    pub dataoff: u32,
    pub datasize: u32,
}

/// `struct dyld_info_command`: rebase/bind/weak/lazy/export offsets.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DyldInfoCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    pub rebase_off: u32,
    pub rebase_size: u32,
    pub bind_off: u32,
    pub bind_size: u32,
    pub weak_bind_off: u32,
    pub weak_bind_size: u32,
    pub lazy_bind_off: u32,
    pub lazy_bind_size: u32,
    pub export_off: u32,
    pub export_size: u32,
}

/// `struct symtab_command`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SymtabCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    pub symoff: u32,
    pub nsyms: u32,
    pub stroff: u32,
    pub strsize: u32,
}

/// `struct dysymtab_command`, prefix only: the 12 `u32`s before
/// `indirectsymoff` (at byte 56) are padding here. `load_file` reads
/// only `indirectsymoff` / `nindirectsyms`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DysymtabCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    pub _pre_indirect: [u32; 12],
    pub indirectsymoff: u32,
    pub nindirectsyms: u32,
}

/// `struct rpath_command`, prefix: the `LC_RPATH` string is at
/// `cmd_start + path.offset` and is NUL-terminated.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RpathCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    pub path: LcStr,
}

/// `struct dylib` prefix inside `struct dylib_command`: only the name
/// offset is read by `load_file`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dylib {
    pub name: LcStr,
}

/// `struct dylib_command`, prefix (`LC_LOAD_DYLIB` and friends).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DylibCommand {
    pub cmd: u32,
    pub cmdsize: u32,
    pub dylib: Dylib,
}

/// `struct routines_command_64`, prefix: `init_address` at byte 8.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoutinesCommand64 {
    pub cmd: u32,
    pub cmdsize: u32,
    pub init_address: u64,
}

/// `struct thread_command` — only the header is modelled; the thread
/// state follows at byte 16 (`flavor`, `count`, then the registers).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadCommand {
    pub cmd: u32,
    pub cmdsize: u32,
}

// Loader globals, mirroring `loader.c:5-18` (+ `tl.h:93-94` for libs).
// Segment/section entries point into `g_file`'s buffer; string entries
// are libc `strdup` allocations. C has no locking around these.
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_file: *mut u8 = ptr::null_mut();
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_filesize: usize = 0;
/// Offset of the selected Mach-O header within `g_file`.
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_slice_off: u64 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_hdr: *const MachHeader64 = ptr::null();
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_segs: [*mut SegmentCommand64; 64] = [ptr::null_mut(); 64];
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_nsegs: i32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_entry_pref: u64 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_image_pref_base: u64 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_slide: u64 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_image_actual: u64 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_routines_init_pref: u64 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_chained_off: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_chained_size: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_bind_off: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_bind_size: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_weak_off: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_weak_size: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_lazy_off: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_lazy_size: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_rebase_off: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_rebase_size: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_symoff: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_nsyms: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_stroff: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_strsize: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_indirect_off: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_nindirect: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_sections: [*mut Section64; 1024] = [ptr::null_mut(); 1024];
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_nsections: i32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_exports_off: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_exports_size: u32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_rpaths: [*mut c_char; 16] = [ptr::null_mut(); 16];
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_nrpaths: i32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_dep_inits: [u64; 512] = [0; 512];
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_ndep_inits: i32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_libs: [*mut c_char; 32] = [ptr::null_mut(); 32];
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_nlibs: i32 = 0;
#[allow(non_upper_case_globals)]
#[no_mangle]
pub static mut g_libhandles: [*mut c_void; 32] = [ptr::null_mut(); 32];

extern "C" {
    fn fopen(path: *const c_char, mode: *const c_char) -> *mut c_void;
    fn fseek(stream: *mut c_void, offset: c_long, whence: c_int) -> c_int;
    fn ftell(stream: *mut c_void) -> c_long;
    fn fread(
        ptr: *mut c_void,
        size: usize,
        nmemb: usize,
        stream: *mut c_void,
    ) -> usize;
    fn fclose(stream: *mut c_void) -> c_int;
    fn malloc(size: usize) -> *mut c_void;
    fn strdup(s: *const c_char) -> *mut c_char;
    fn strerror(errnum: c_int) -> *mut c_char;
}

const SEEK_SET: c_int = 0;
const SEEK_END: c_int = 2;

/// Size of the modelled `mach_header_64` / `segment_command_64` /
/// `section_64` (for advancing over load commands).
const SIZEOF_MACH_HEADER_64: usize = 32;
const SIZEOF_SEGMENT_COMMAND_64: usize = 72;
const SIZEOF_SECTION_64: usize = 80;
const SIZEOF_FAT_HEADER: usize = 8;
const SIZEOF_FAT_ARCH: usize = 20;

static EMPTY_CSTR: [u8; 1] = [0];

fn rd_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let s = bytes.get(off..end)?;
    Some(u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}

fn rd_u64(bytes: &[u8], off: usize) -> Option<u64> {
    let end = off.checked_add(8)?;
    let s = bytes.get(off..end)?;
    Some(u64::from_ne_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

/// C `strcmp(name16, target)` on a fixed 16-byte Mach-O name field:
/// compare up to the first NUL (or all 16 bytes if unterminated).
fn name16_eq(field: &[u8], target: &[u8]) -> bool {
    let upto_nul = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..upto_nul] == target
}

/// Pointer into the file buffer at `off`, or null if past the end
/// (C would form the out-of-bounds pointer anyway).
unsafe fn ptr_at<T>(base: *mut u8, off: usize, len: usize) -> *mut T {
    unsafe {
        if off > len {
            ptr::null_mut()
        } else {
            base.add(off) as *mut T
        }
    }
}

/// `strdup` of the NUL-terminated string at `start` in the file buffer.
/// Unterminated strings are truncated at the buffer end (C reads on
/// into whatever follows the allocation). Returns null only on
/// out-of-range start or allocation failure.
unsafe fn strdup_at(base: *mut u8, bytes: &[u8], start: usize) -> *mut c_char {
    unsafe {
        if start >= bytes.len() {
            return ptr::null_mut();
        }
        match bytes[start..].iter().position(|&b| b == 0) {
            Some(_) => strdup(base.add(start) as *const c_char),
            None => {
                // Ensure termination for libc strdup without reading past.
                match std::ffi::CString::new(&bytes[start..]) {
                    Ok(tmp) => strdup(tmp.as_ptr()),
                    Err(_) => ptr::null_mut(),
                }
            }
        }
    }
}

/// C `%#x` formatting: `0x…` lowercase, but plain `0` for zero.
fn hash_x(v: u32) -> String {
    if v == 0 {
        String::from("0")
    } else {
        format!("{v:#x}")
    }
}

/// Port of `sym_name` (`loader.c:19-24`): the `n_strx` of the idx-th
/// 16-byte `nlist_64` selects a string in the string table. Returns a
/// pointer into the file buffer, or `""` when out of range.
pub fn sym_name(idx: u32) -> *const c_char {
    unsafe {
        let empty = EMPTY_CSTR.as_ptr() as *const c_char;
        if idx >= g_nsyms || g_file.is_null() {
            return empty;
        }
        let bytes = std::slice::from_raw_parts(g_file, g_filesize);
        let entry_off = (g_slice_off as usize)
            .checked_add(g_symoff as usize)
            .and_then(|o| (idx as usize).checked_mul(16).and_then(|m| o.checked_add(m)));
        let strx = entry_off
            .and_then(|o| rd_u32(bytes, o))
            .unwrap_or(u32::MAX);
        if strx < g_strsize {
            if let Some(off) = (g_slice_off as usize)
                .checked_add(g_stroff as usize)
                .and_then(|o| o.checked_add(strx as usize))
            {
                if off < bytes.len() {
                    // C returns the pointer even if unterminated in the
                    // table; callers only read up to the NUL.
                    return g_file.add(off) as *const c_char;
                }
            }
        }
        empty
    }
}

/// Port of `prot_of` (`loader.c:25`): `VM_PROT_*` bits -> `PROT_*`.
pub fn prot_of(p: u32) -> c_int {
    let mut r: c_int = 0;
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

/// Port of `load_file` (`loader.c:27-113`). Returns true iff an entry
/// point was found (`g_entry_pref != 0`); the file stays in `g_file`
/// either way. Error messages go to stderr exactly as in C; there is
/// no `exit` here (the caller decides the exit code).
pub fn load_file(path: &CStr) -> bool {
    unsafe {
        let mode = b"rb\0";
        let f = fopen(path.as_ptr(), mode.as_ptr() as *const c_char);
        if f.is_null() {
            // Capture errno before anything else can overwrite it,
            // then format with libc strerror like the C code.
            let code = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(0);
            let err = strerror(code);
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(b"tl-run: cannot open ");
            let _ = stderr.write_all(path.to_bytes());
            let _ = stderr.write_all(b": ");
            if !err.is_null() {
                let _ = stderr.write_all(CStr::from_ptr(err).to_bytes());
            }
            let _ = stderr.write_all(b"\n");
            return false;
        }
        fseek(f, 0, SEEK_END);
        let sz_long = ftell(f);
        fseek(f, 0, SEEK_SET);
        if sz_long < 0 {
            fclose(f);
            return false;
        }
        let sz = sz_long as usize;
        // C assigns g_file before the fread check and only updates
        // g_filesize after a full read; a short read returns false
        // silently with g_filesize left at its previous value.
        let buf = malloc(sz) as *mut u8;
        if buf.is_null() {
            fclose(f);
            return false;
        }
        g_file = buf;
        if fread(buf as *mut c_void, 1, sz, f) != sz {
            fclose(f);
            return false;
        }
        fclose(f);
        g_filesize = sz;

        if sz < 4 {
            // C reads the magic out of bounds here; bail out instead.
            return false;
        }
        let bytes = std::slice::from_raw_parts(g_file, g_filesize);
        let magic = rd_u32(bytes, 0).unwrap_or(0);

        if magic == FAT_MAGIC || magic == FAT_CIGAM {
            // Fat header is big-endian; C byte-swaps unconditionally.
            let nfat = rd_u32(bytes, 4).map_or(0, u32::swap_bytes);
            let mut found = false;
            for i in 0..nfat {
                let arch_off = SIZEOF_FAT_HEADER
                    .checked_add((i as usize).checked_mul(SIZEOF_FAT_ARCH).unwrap_or(usize::MAX))
                    .unwrap_or(usize::MAX);
                let ct = rd_u32(bytes, arch_off).map_or(0, u32::swap_bytes);
                if ct == CPU_TYPE_ARM64 {
                    g_slice_off =
                        rd_u32(bytes, arch_off.saturating_add(8)).map_or(0, u32::swap_bytes)
                            as u64;
                    found = true;
                    break;
                }
            }
            if !found {
                eprintln!("tl-run: fat binary has no arm64 slice");
                return false;
            }
        } else if magic == MH_MAGIC_64 {
            g_slice_off = 0;
        } else {
            eprintln!("tl-run: not a Mach-O binary (magic {})", hash_x(magic));
            return false;
        }

        let slice = g_slice_off as usize;
        g_hdr = ptr_at::<MachHeader64>(g_file, slice, bytes.len()) as *const MachHeader64;
        if rd_u32(bytes, slice).unwrap_or(0) != MH_MAGIC_64 {
            eprintln!("tl-run: slice is not Mach-O 64");
            return false;
        }
        let cputype = match rd_u32(bytes, slice + 4) {
            Some(v) => v,
            None => return false,
        };
        // CPU_TYPE_ARM == 12, ABI64 bit stripped (see header TODOs).
        if (cputype & 0x00FF_FFFF) != CPU_TYPE_ARM {
            eprintln!(
                "tl-run: cpu type {} is not arm64 - nothing to translate",
                hash_x(cputype)
            );
            return false;
        }

        // Reset per-image state (note: g_nlibs / g_slide / g_image_actual
        // deliberately not reset — see TODOs).
        g_exports_off = 0;
        g_exports_size = 0;
        g_nrpaths = 0;
        g_chained_off = 0;
        g_chained_size = 0;
        g_rebase_off = 0;
        g_rebase_size = 0;
        g_bind_off = 0;
        g_bind_size = 0;
        g_weak_off = 0;
        g_weak_size = 0;
        g_lazy_off = 0;
        g_lazy_size = 0;
        g_symoff = 0;
        g_nsyms = 0;
        g_stroff = 0;
        g_strsize = 0;
        g_indirect_off = 0;
        g_nindirect = 0;
        g_nsections = 0;
        g_routines_init_pref = 0;
        g_image_pref_base = 0;

        let ncmds = rd_u32(bytes, slice + 16).unwrap_or(0);
        let cmds_start = slice.saturating_add(SIZEOF_MACH_HEADER_64);

        // First pass: collect load commands.
        g_nsegs = 0;
        g_entry_pref = 0;
        let mut p = cmds_start;
        for _ in 0..ncmds {
            let Some(cmd) = rd_u32(bytes, p) else { break };
            let Some(cmdsize) = rd_u32(bytes, p + 4) else { break };
            match cmd {
                LC_SEGMENT_64 => {
                    let vmaddr = rd_u64(bytes, p + 24).unwrap_or(0);
                    let vmsize = rd_u64(bytes, p + 32).unwrap_or(0);
                    let nsects = rd_u32(bytes, p + 64).unwrap_or(0);
                    if g_nsegs < 64 {
                        g_segs[g_nsegs as usize] =
                            ptr_at::<SegmentCommand64>(g_file, p, bytes.len());
                        g_nsegs += 1;
                    }
                    // All-or-nothing per segment, as in C.
                    if (g_nsections as i64 + nsects as i64) <= 1024 {
                        for s in 0..nsects {
                            let sec_off = p
                                .saturating_add(SIZEOF_SEGMENT_COMMAND_64)
                                .saturating_add((s as usize).saturating_mul(SIZEOF_SECTION_64));
                            g_sections[g_nsections as usize] =
                                ptr_at::<Section64>(g_file, sec_off, bytes.len());
                            g_nsections += 1;
                        }
                    }
                    let segname = bytes.get(p + 8..p + 24).unwrap_or(&[]);
                    if g_image_pref_base == 0
                        && vmsize != 0
                        && !name16_eq(segname, b"__PAGEZERO")
                    {
                        g_image_pref_base = vmaddr;
                    }
                }
                // C first pass: `g_entry_pref = g_segs[0] ? 0 : 0;`
                // (the `entry_point_command` is otherwise ignored).
                LC_MAIN => {
                    g_entry_pref = 0;
                }
                LC_DYLD_CHAINED_FIXUPS => {
                    g_chained_off = rd_u32(bytes, p + 8).unwrap_or(0);
                    g_chained_size = rd_u32(bytes, p + 12).unwrap_or(0);
                }
                LC_DYLD_INFO | LC_DYLD_INFO_ONLY => {
                    g_rebase_off = rd_u32(bytes, p + 8).unwrap_or(0);
                    g_rebase_size = rd_u32(bytes, p + 12).unwrap_or(0);
                    g_bind_off = rd_u32(bytes, p + 16).unwrap_or(0);
                    g_bind_size = rd_u32(bytes, p + 20).unwrap_or(0);
                    g_weak_off = rd_u32(bytes, p + 24).unwrap_or(0);
                    g_weak_size = rd_u32(bytes, p + 28).unwrap_or(0);
                    g_lazy_off = rd_u32(bytes, p + 32).unwrap_or(0);
                    g_lazy_size = rd_u32(bytes, p + 36).unwrap_or(0);
                    g_exports_off = rd_u32(bytes, p + 40).unwrap_or(0);
                    g_exports_size = rd_u32(bytes, p + 44).unwrap_or(0);
                }
                LC_SYMTAB => {
                    g_symoff = rd_u32(bytes, p + 8).unwrap_or(0);
                    g_nsyms = rd_u32(bytes, p + 12).unwrap_or(0);
                    g_stroff = rd_u32(bytes, p + 16).unwrap_or(0);
                    g_strsize = rd_u32(bytes, p + 20).unwrap_or(0);
                }
                LC_DYSYMTAB => {
                    g_indirect_off = rd_u32(bytes, p + 56).unwrap_or(0);
                    g_nindirect = rd_u32(bytes, p + 60).unwrap_or(0);
                }
                LC_DYLD_EXPORTS_TRIE => {
                    g_exports_off = rd_u32(bytes, p + 8).unwrap_or(0);
                    g_exports_size = rd_u32(bytes, p + 12).unwrap_or(0);
                }
                LC_RPATH => {
                    if g_nrpaths < 16 {
                        let name_off = rd_u32(bytes, p + 8).unwrap_or(0) as usize;
                        let start = p.saturating_add(name_off);
                        let s = strdup_at(g_file, bytes, start);
                        if !s.is_null() {
                            g_rpaths[g_nrpaths as usize] = s;
                            g_nrpaths += 1;
                        }
                    }
                }
                LC_LOAD_DYLIB | LC_LOAD_WEAK_DYLIB | LC_REEXPORT_DYLIB
                | LC_LOAD_UPWARD_DYLIB => {
                    if g_nlibs < 32 {
                        let name_off = rd_u32(bytes, p + 8).unwrap_or(0) as usize;
                        let start = p.saturating_add(name_off);
                        let s = strdup_at(g_file, bytes, start);
                        if !s.is_null() {
                            g_libs[g_nlibs as usize] = s;
                            g_nlibs += 1;
                        }
                    }
                }
                LC_ROUTINES_64 => {
                    g_routines_init_pref = rd_u64(bytes, p + 8).unwrap_or(0);
                }
                // C first-pass LC_THREAD/LC_UNIXTHREAD loop is dead
                // (breaks immediately, no state read); entry capture
                // happens in the second pass below.
                LC_THREAD | LC_UNIXTHREAD => {}
                _ => {}
            }
            match p.checked_add(cmdsize as usize) {
                Some(next) => p = next,
                None => break,
            }
        }

        // Second pass: entry point. LC_MAIN is relative to
        // g_image_pref_base; a thread command's pc is state[32] in
        // arm64_thread_state64{x[29],fp,lr,sp,pc} after a 16-byte
        // thread_command + flavor/count header.
        let mut q = cmds_start;
        for _ in 0..ncmds {
            let Some(cmd) = rd_u32(bytes, q) else { break };
            let Some(cmdsize) = rd_u32(bytes, q + 4) else { break };
            if cmd == LC_MAIN {
                if let Some(entryoff) = rd_u64(bytes, q + 8) {
                    g_entry_pref = g_image_pref_base.wrapping_add(entryoff);
                }
            }
            if (cmd == LC_THREAD || cmd == LC_UNIXTHREAD) && g_entry_pref == 0 {
                if cmdsize >= 16 + 33 * 8 {
                    if let Some(pc) = rd_u64(bytes, q + 16 + 32 * 8) {
                        g_entry_pref = pc;
                    }
                }
            }
            match q.checked_add(cmdsize as usize) {
                Some(next) => q = next,
                None => break,
            }
        }

        if g_entry_pref == 0 {
            // Fallback: __text section addr (first match wins).
            let nsec = g_nsections.max(0) as usize;
            for i in 0..nsec {
                let secptr = g_sections[i];
                if secptr.is_null() {
                    continue;
                }
                let off = (secptr as usize).wrapping_sub(g_file as usize);
                let sectname = bytes.get(off..off + 16).unwrap_or(&[]);
                if name16_eq(sectname, b"__text") {
                    g_entry_pref = rd_u64(bytes, off + 32).unwrap_or(0);
                    break;
                }
            }
        }
        g_entry_pref != 0
    }
}
