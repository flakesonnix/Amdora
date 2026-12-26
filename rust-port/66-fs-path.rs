//! Slice 66 — `std::filesystem::path` host-call conversion block and the
//! `stat$INODE64` remap entries used by `resolve_symbol`.
//!
//! C sources ported:
//! - `src/hostcall.c:2099-2132` — the `std::filesystem` block inside
//!   `host_call_dispatch` (`hostcall.c:1635`): entered when the import
//!   name contains `__fs10filesystem`; `x0` is always a `path *`
//!   (member `this` or free-function first argument) whose embedded
//!   `basic_string` sits at `path+0` (`hostcall.c:2100-2101`).
//! - `src/hostcall.c:105-126` — the `$INODE64` remap table and candidate
//!   construction inside `resolve_symbol` (`hostcall.c:71-136`): exact
//!   `strcmp` match on the already underscore-stripped name
//!   (`hostcall.c:73`), mapped candidate first, original name second.
//! - `src/hostcall.c:1570-1607` — helpers the block calls:
//!   `str_c2a` (guest classic `basic_string` -> host alternate layout),
//!   `str_a2c` (alternate -> classic) and `str_obj_ok` (`a != 0`).
//!   Copied here locally so this slice is self-contained; see TODO 1.
//! - `src/tl.h:28-29` — `tl_host_call` extern; `src/tl.h:38` —
//!   `g_trace_imports`; `src/tl.h:56-58` — `strip_pac` (forwards to
//!   `strip_pac_impl`); `src/tl.h:61` — `Cpu` layout.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - Classification is substring (`strstr`) based, in C's order:
//!   `__statusE` / `symlink_statusE` (status sret) wins over the
//!   path-returning needles `10__filenameE`, `13__parent_pathE`,
//!   `16__root_directoryE`, `9extensionE`, `4stemE`, `12__root_nameE`,
//!   `10root_pathE`, which win over `6stringB` (`path::string`);
//!   anything else under `__fs10filesystem` is a plain call. When a
//!   name matches both a path needle and `6stringB`, the copy size is
//!   the path size (32), per C's `sret_path ? 32 : 24`.
//! - `conv_x1` is `name` contains `ERKS` and `x1 != x0` and `x1 != 0`.
//!   Before the host call, `x0`'s string (at `path+0`) is converted
//!   classic -> alternate when `x0 != 0`, and `x1`'s likewise when
//!   `conv_x1`. After the call both are converted back, with one
//!   asymmetry: the status branch does NOT revert `x1` (see TODO 5).
//! - Status branch: host buffer is a zeroed 16-byte temp passed as the
//!   hidden first argument; only the first 8 bytes (`file_status`,
//!   two enums) are copied to guest `x8` when `x8 != 0`. The result
//!   object at `x8` is NOT string-converted. `x0 := x8`.
//! - Path/string branch: zeroed 64-byte temp as hidden first argument;
//!   32 bytes (path) or 24 bytes (string) are copied to `x8` when
//!   `x8 != 0`, and the string at result+0 (the path's embedded string,
//!   or the string result itself) is converted alternate -> classic.
//!   `x0 := x8`. The host call's return value is discarded in both
//!   sret branches.
//! - Sret branches pass only guest `x0..=x4` after the temp pointer
//!   (guest `x5` is dropped); the plain branch passes `x0..=x5`.
//!   All branches pass `stack_args = NULL, n_stack = 0`.
//! - Plain branch: host return value becomes `x0`; under
//!   `g_trace_imports` it logs `tl-run: pathcall %s -> %#lx` with the
//!   return value. Sret branches log nothing.
//! - Every handled branch ends with `x0` as above and
//!   `pc = strip_pac(x30)` (the guest return address register).
//! - `$INODE64` candidates: `[mapped, name]` when remapped, else
//!   `[name]` — mapped first, no de-duplication, exact match only.
//!
//! Integration TODOs:
//! 1. Merge the locally defined `Cpu`, `CPU`, the `extern "C"` block,
//!    and `str_c2a`/`str_a2c`/`str_obj_ok` (+ `_bytes` cores) with the
//!    shared definitions of the earlier slices (slice 64,
//!    `rust-port/64-string-layout.rs`, owns the canonical
//!    `str_c2a`/`str_a2c`/`str_obj_ok`); deduplicate there, do not
//!    keep two live copies against the same guest buffers.
//! 2. Wire `try_handle_fs_path_call` / `try_handle_fs_path_call_current`
//!    into `host_call_dispatch` at the C position (`hostcall.c:2099`):
//!    after the math-FP and printf-FP checks, before the `sret_tab`
//!    block at `hostcall.c:2133`. `true` maps to C's `return`.
//! 3. `resolve_symbol` (its own slice) must build its candidate list
//!    from `inode64_candidates` at `hostcall.c:105-126`, preserving
//!    the surrounding search order (libSystem -> `RTLD_DEFAULT` ->
//!    `g_libs` handles -> `RTLD_DEFAULT`), which is not ported here.
//!    Callers pass the underscore-stripped name, exactly as C does
//!    after `hostcall.c:73`; `inode64_remap("_stat")` is `None`.
//! 4. `FileStatus` is an opaque 8-byte blob: C only `memcpy`s it. If a
//!    shared types slice defines the host `file_status` layout, wire
//!    field accessors there; do not interpret the enums in this slice.
//! 5. Known C asymmetry kept on purpose: the status branch reverts
//!    `x0` but not `x1`, even when `conv_x1` converted it. In practice
//!    the status manglings do not contain `ERKS`, so `conv_x1` is
//!    false there; revisit only with a mangling that proves otherwise.

use std::cell::RefCell;
use std::ffi::{c_long, c_void};
use std::ptr;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// `tl.h:28` — call a host function pointer with up to 6 GP
    /// arguments plus optional stack arguments. The fs-path block
    /// always passes `stack_args = NULL, n_stack = 0`.
    fn tl_host_call(
        fn_ptr: *mut c_void,
        a0: c_long,
        a1: c_long,
        a2: c_long,
        a3: c_long,
        a4: c_long,
        a5: c_long,
        stack_args: *mut u64,
        n_stack: c_long,
    ) -> c_long;
    /// `memory.c` `strip_pac_impl` (`tl.h:57`): PAC-stripped
    /// `strip_pac` target for the guest return address.
    fn strip_pac_impl(addr: u64) -> u64;
    /// `tl.h:38`, defined in `memory.c`: gates the plain-branch trace.
    static mut g_trace_imports: bool;
}

/// Shape of `tl_host_call` (`tl.h:28`), as a callback so the core
/// handler below can be exercised without the C globals. The real
/// entry points (`try_handle_fs_path_call[_current]`) pass a closure
/// over the extern `tl_host_call`.
pub type HostCallFn = dyn Fn(
        *mut c_void,
        c_long,
        c_long,
        c_long,
        c_long,
        c_long,
        c_long,
        *mut u64,
        c_long,
    ) -> c_long;

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODO 1)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (`V` renamed `v_overflow`, the C `v[32][2]` renamed `simd`).
/// A fresh value is all-zero, matching the zero-initialised C
/// thread-local. Only `x` and `pc` are touched by this slice.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_overflow: bool,
    pub simd: [[u64; 2]; 32],
}

impl Cpu {
    pub const fn new() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            n: false,
            z: false,
            c: false,
            v_overflow: false,
            simd: [[0; 2]; 32],
        }
    }
}

thread_local! {
}

/// Integration: `CPU` delegates to the canonical glue CPU storage
/// (one Cpu per thread shared by all slices, as C's `_Thread_local cpu`).
pub struct CpuLocalKey;
impl CpuLocalKey {
    pub fn with<R>(&self, f: impl FnOnce(&std::cell::RefCell<Cpu>) -> R) -> R {
        crate::glue::with_cpu_refcell(f)
    }
}
pub static CPU: CpuLocalKey = CpuLocalKey;

// ---------------------------------------------------------------------------
// `$INODE64` remap entries (`hostcall.c:105-110`)
// ---------------------------------------------------------------------------

/// `hostcall.c:105-110`: guest import name -> host `$INODE64` symbol.
/// Order and spelling are C's, verbatim. Lookup is exact-match on the
/// underscore-stripped name (`hostcall.c:73`); the table is consulted
/// before the original name, so the mapped candidate comes first.
pub const INODE64_REMAP: [(&str, &str); 11] = [
    ("stat", "stat$INODE64"),
    ("fstat", "fstat$INODE64"),
    ("lstat", "lstat$INODE64"),
    ("fstatat", "fstatat$INODE64"),
    ("stat64", "stat$INODE64"),
    ("fstat64", "fstat$INODE64"),
    ("lstat64", "lstat$INODE64"),
    ("fstatat64", "fstatat$INODE64"),
    ("statfs", "statfs$INODE64"),
    ("fstatfs", "fstatfs$INODE64"),
    ("getfsstat", "getfsstat$INODE64"),
];

/// First `$INODE64` mapping for `name` (`hostcall.c:111-112`:
/// linear scan, `strcmp`, first hit wins), or `None` when unmapped.
/// `name` is the stripped name as in `resolve_symbol` — no leading
/// underscore handling here, because C's remap scan sees none either.
pub fn inode64_remap(name: &str) -> Option<&'static str> {
    INODE64_REMAP
        .iter()
        .find(|(from, _)| *from == name)
        .map(|(_, to)| *to)
}

/// Candidate symbol names for `resolve_symbol`'s `dlsym` search, in
/// C order (`hostcall.c:113-115`): the `$INODE64` name first when
/// remapped, then the original name. Yields one item when unmapped,
/// two when remapped, then ends.
pub struct Inode64Candidates<'a> {
    mapped: Option<&'static str>,
    name: &'a str,
    emitted_mapped: bool,
    emitted_name: bool,
}

impl<'a> Iterator for Inode64Candidates<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        if !self.emitted_mapped {
            self.emitted_mapped = true;
            if let Some(mapped) = self.mapped {
                return Some(mapped);
            }
        }
        if !self.emitted_name {
            self.emitted_name = true;
            return Some(self.name);
        }
        None
    }
}

/// Build the candidate list exactly as `hostcall.c:111-115` does:
/// `cands = [mapped?, name]`, `ncand` = 2 or 1.
pub fn inode64_candidates(name: &str) -> Inode64Candidates<'_> {
    Inode64Candidates {
        mapped: inode64_remap(name),
        name,
        emitted_mapped: false,
        emitted_name: false,
    }
}

// ---------------------------------------------------------------------------
// libc++ `basic_string` layout conversion (`hostcall.c:1570-1607`)
//
// Guest code was compiled with the classic layout (short: data@0,
// size/is_long in byte 23; long: data@0, size@8, cap/is_long@16 with
// the long bit in bit 63) while host libc++ (macOS 15, abi ne190102)
// uses the alternate layout (short: size/is_long in byte 0, data@1;
// long: is_long/cap@0, size@8, data@16). A `std::filesystem::path`
// begins with such a string, so the conversion at `path+0` is just
// this conversion applied at the path pointer itself.
// ---------------------------------------------------------------------------

/// Size of a libc++ `basic_string<char>` object in both layouts.
pub const BASIC_STRING_SIZE: usize = 24;
/// Byte offset of the string inside `std::filesystem::path`:
/// the first member (`hostcall.c:2100-2101`).
pub const PATH_STRING_OFFSET: usize = 0;

/// `hostcall.c:1607` `str_obj_ok`: guest this/out pointers are valid
/// by construction; the only test C performs is non-null.
pub const fn str_obj_ok(addr: u64) -> bool {
    addr != 0
}

fn load_u64(p: &[u8; BASIC_STRING_SIZE], off: usize) -> u64 {
    u64::from_ne_bytes(p[off..off + 8].try_into().unwrap())
}

fn store_u64(p: &mut [u8; BASIC_STRING_SIZE], off: usize, v: u64) {
    p[off..off + 8].copy_from_slice(&v.to_ne_bytes());
}

/// `str_c2a` core (`hostcall.c:1570-1576`) on the 24 object bytes:
/// guest classic -> host alternate. Short sizes above 22 are clamped
/// to 22, exactly as in C (the copy and the stored size both clamp).
pub fn str_c2a_bytes(p: &mut [u8; BASIC_STRING_SIZE]) {
    if p[23] & 0x80 != 0 {
        let data = load_u64(p, 0);
        let size = load_u64(p, 8);
        let w2 = load_u64(p, 16);
        // Host stores cap/endian_factor(2) in bits 1..63:
        // word = is_long | cap (cap even), C mask drops bit 0.
        let nw0 = (w2 & 0x7FFF_FFFF_FFFF_FFFE) | 1;
        store_u64(p, 0, nw0);
        store_u64(p, 8, size);
        store_u64(p, 16, data);
    } else {
        let sz = ((p[23] & 0x7F) as usize).min(22);
        let buf = *p;
        p.fill(0);
        p[0] = (sz as u8) << 1;
        p[1..1 + sz].copy_from_slice(&buf[..sz]);
    }
}

/// `str_a2c` core (`hostcall.c:1578-1586`) on the 24 object bytes:
/// host alternate -> guest classic. Short sizes above 22 clamp to
/// 22, exactly as in C.
pub fn str_a2c_bytes(p: &mut [u8; BASIC_STRING_SIZE]) {
    let w0 = load_u64(p, 0);
    if w0 & 1 != 0 {
        // Host cap field is actual/2, hence the shift back.
        let cap = (w0 >> 1) << 1;
        let size = load_u64(p, 8);
        let data = load_u64(p, 16);
        let w2 = cap | (1u64 << 63);
        store_u64(p, 0, data);
        store_u64(p, 8, size);
        store_u64(p, 16, w2);
    } else {
        let sz = ((p[0] >> 1) as usize).min(22);
        let buf = *p;
        p.fill(0);
        p[..sz].copy_from_slice(&buf[1..1 + sz]);
        p[23] = sz as u8;
    }
}

/// `str_c2a` (`hostcall.c:1570`) at a raw object pointer.
///
/// # Safety
/// `p` must point to at least `BASIC_STRING_SIZE` writable bytes
/// holding a guest-classic `basic_string` (for this slice: the string
/// at `path + PATH_STRING_OFFSET`, i.e. at the path pointer itself).
pub unsafe fn str_c2a(p: *mut u8) {
    // SAFETY: caller guarantees the 24 writable bytes above.
    unsafe { str_c2a_bytes(&mut *p.cast::<[u8; BASIC_STRING_SIZE]>()) }
}

/// `str_a2c` (`hostcall.c:1578`) at a raw object pointer.
///
/// # Safety
/// `p` must point to at least `BASIC_STRING_SIZE` writable bytes
/// holding a host-alternate `basic_string`.
pub unsafe fn str_a2c(p: *mut u8) {
    // SAFETY: caller guarantees the 24 writable bytes above.
    unsafe { str_a2c_bytes(&mut *p.cast::<[u8; BASIC_STRING_SIZE]>()) }
}

// ---------------------------------------------------------------------------
// fs-path call classification (`hostcall.c:2099-2114`)
// ---------------------------------------------------------------------------

/// Caller-visible shape of a `std::filesystem` host call, after C's
/// substring tests. `Plain` covers everything else under the guard
/// (constructors, `operator/=`, `has_filename`, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsPathCallKind {
    /// `__statusE` / `symlink_statusE`: returns `file_status`
    /// (2 enums = 8 bytes) via sret (`hostcall.c:2106`).
    Status,
    /// `filename` / `parent_path` / `root_directory` / `extension` /
    /// `stem` / `root_name` / `root_path`: returns a `path` via sret,
    /// 32 bytes copied back (`hostcall.c:2113, 2120`).
    PathSret,
    /// `path::string`: returns a `basic_string` via sret, 24 bytes
    /// copied back (`hostcall.c:2114, 2120`).
    StringSret,
    /// Any other `__fs10filesystem` name: plain host call through
    /// `x0..=x5`, result returned in `x0` (`hostcall.c:2127`).
    Plain,
}

/// Bytes of `file_status` copied from the status temp (`hostcall.c:2110`).
pub const FILE_STATUS_SIZE: usize = 8;
/// Bytes of a returned `path` copied from the sret temp
/// (`hostcall.c:2120`, `sret_path ? 32 : ...`).
pub const PATH_SRET_SIZE: usize = 32;
/// Bytes of a returned `string` copied from the sret temp
/// (`hostcall.c:2120`, `... : 24`).
pub const STRING_SRET_SIZE: usize = 24;
/// Status branch temp size, zeroed before the call (`hostcall.c:2107`).
pub const STATUS_TMP_SIZE: usize = 16;
/// Path/string branch temp size, zeroed before the call
/// (`hostcall.c:2116`).
pub const SRET_TMP_SIZE: usize = 64;

impl FsPathCallKind {
    /// Bytes copied from the host temp back to guest `x8`
    /// (`hostcall.c:2110, 2120`); 0 for the plain branch.
    pub const fn sret_size(self) -> usize {
        match self {
            FsPathCallKind::Status => FILE_STATUS_SIZE,
            FsPathCallKind::PathSret => PATH_SRET_SIZE,
            FsPathCallKind::StringSret => STRING_SRET_SIZE,
            FsPathCallKind::Plain => 0,
        }
    }

    pub const fn is_sret(self) -> bool {
        match self {
            FsPathCallKind::Plain => false,
            FsPathCallKind::Status | FsPathCallKind::PathSret | FsPathCallKind::StringSret => {
                true
            }
        }
    }
}

/// `file_status` as returned through sret: two enums, 8 bytes total
/// (`hostcall.c:2106`). Opaque here — C only `memcpy`s these bytes
/// into the guest result (see TODO 4).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileStatus {
    pub bytes: [u8; FILE_STATUS_SIZE],
}

/// Guard needle (`hostcall.c:2099`): the block runs iff the import
/// name contains this substring.
pub const FS_GUARD_NEEDLE: &[u8] = b"__fs10filesystem";
/// Status needles, tested first (`hostcall.c:2105`).
pub const STATUS_NEEDLES: [&[u8]; 2] = [b"__statusE", b"symlink_statusE"];
/// Path-sret needles (`hostcall.c:2113`): `filename`, `parent_path`,
/// `root_directory`, `extension`, `stem`, `root_name`, `root_path`.
pub const PATH_SRET_NEEDLES: [&[u8]; 7] = [
    b"10__filenameE",
    b"13__parent_pathE",
    b"16__root_directoryE",
    b"9extensionE",
    b"4stemE",
    b"12__root_nameE",
    b"10root_pathE",
];
/// String-sret needle (`hostcall.c:2114`): `path::string`.
pub const STRING_SRET_NEEDLE: &[u8] = b"6stringB";
/// Second-argument conversion marker (`hostcall.c:2102`): manglings
/// carrying a `const basic_string &` (or path) second parameter.
pub const CONV_X1_NEEDLE: &[u8] = b"ERKS";

/// `strstr(haystack, needle) != NULL` for byte strings, mirroring C
/// substring search (an empty needle always matches, as in `strstr`).
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Classify an import name (the raw bytes of the C string, without
/// its terminating NUL) exactly as `hostcall.c:2099-2114` does.
/// Returns `None` when the `__fs10filesystem` guard does not match
/// and the fs-path block would not run at all. Precedence is C's:
/// status, then path, then string, then plain.
pub fn classify_fs_path_call(name: &[u8]) -> Option<FsPathCallKind> {
    if !contains_bytes(name, FS_GUARD_NEEDLE) {
        return None;
    }
    if STATUS_NEEDLES.iter().any(|n| contains_bytes(name, n)) {
        return Some(FsPathCallKind::Status);
    }
    if PATH_SRET_NEEDLES.iter().any(|n| contains_bytes(name, n)) {
        return Some(FsPathCallKind::PathSret);
    }
    if contains_bytes(name, STRING_SRET_NEEDLE) {
        return Some(FsPathCallKind::StringSret);
    }
    Some(FsPathCallKind::Plain)
}

/// `&str` form of [`classify_fs_path_call`]. Mangled import names are
/// ASCII, so this loses nothing against the C `char *` name.
pub fn classify_fs_path_call_str(name: &str) -> Option<FsPathCallKind> {
    classify_fs_path_call(name.as_bytes())
}

/// Whether `host_call_dispatch` would take the fs-path block for this
/// name (`hostcall.c:2099` guard).
pub fn is_fs_path_call(name: &[u8]) -> bool {
    classify_fs_path_call(name).is_some()
}

// ---------------------------------------------------------------------------
// The fs-path block (`hostcall.c:2099-2132`)
// ---------------------------------------------------------------------------

/// `%#lx` rendering for the plain-branch trace (`hostcall.c:2130`):
/// lowercase hex with `0x` prefix, but plain `0` for zero (the `#`
/// flag adds the prefix only for non-zero values). The `long` value
/// is reinterpreted unsigned, as `%lx` does.
fn c_hex_long(v: c_long) -> String {
    let v = v as u64;
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// Core of the `hostcall.c:2099-2132` block, with the host-call and
/// PAC-strip operations as parameters so the conversion/copy logic
/// can run against plain buffers in tests. Returns `false` without
/// touching `cpu` when `name` is not an `__fs10filesystem` import
/// (C falls through to the next dispatch block); `true` when handled
/// (C `return`s, with `pc = strip_pac(x30)` already applied).
///
/// `name` is the import name's bytes without a terminating NUL.
/// `host_fn` is the resolved host function pointer passed through to
/// `host_call` unchanged, as C passes `fn`.
pub fn try_handle_fs_path_call_with(
    cpu: &mut Cpu,
    name: &[u8],
    host_fn: *mut c_void,
    host_call: &HostCallFn,
    strip_pac: &dyn Fn(u64) -> u64,
    trace_imports: bool,
) -> bool {
    let Some(kind) = classify_fs_path_call(name) else {
        return false;
    };
    // Snapshot the argument registers once. C re-reads `cpu.x[...]`
    // around the host call, but `tl_host_call` runs host code that
    // cannot observe the guest `cpu` struct, so the values are the
    // same before and after; `x8` (guest sret destination) and `x30`
    // (guest return address) are read from the snapshot too.
    let regs = cpu.x;
    let (x0, x1, x2, x3, x4, x5) = (regs[0], regs[1], regs[2], regs[3], regs[4], regs[5]);
    let x8 = regs[8];
    let x30 = regs[30];

    // `hostcall.c:2102-2104`: convert the path string at x0+0, and
    // the x1 string when the mangling carries a second string/path
    // parameter (`ERKS`) at a distinct non-null address.
    let conv_x1 = contains_bytes(name, CONV_X1_NEEDLE) && x1 != x0 && str_obj_ok(x1);
    if str_obj_ok(x0) {
        // SAFETY: `str_obj_ok` is C's validity test; a non-null guest
        // path pointer addresses at least the 24-byte string at +0 in
        // the mapped guest/host regions this dispatcher operates on.
        unsafe { str_c2a(x0 as *mut u8) }
    }
    if conv_x1 {
        // SAFETY: as above, for the distinct non-null `x1`.
        unsafe { str_c2a(x1 as *mut u8) }
    }

    match kind {
        FsPathCallKind::Status => {
            // `hostcall.c:2106-2111`: file_status via sret.
            let mut tmp = [0u8; STATUS_TMP_SIZE];
            let _ = host_call(
                host_fn,
                tmp.as_mut_ptr() as c_long,
                x0 as c_long,
                x1 as c_long,
                x2 as c_long,
                x3 as c_long,
                x4 as c_long,
                ptr::null_mut(),
                0,
            );
            if str_obj_ok(x0) {
                // SAFETY: same object converted above; host layout now.
                unsafe { str_a2c(x0 as *mut u8) }
            }
            // QUIRK (preserved, see TODO 5): C does not revert `x1`
            // on this branch, even if `conv_x1` converted it.
            if x8 != 0 {
                // SAFETY: `x8` is the guest sret destination; C
                // `memcpy`s FILE_STATUS_SIZE bytes there.
                unsafe {
                    ptr::copy_nonoverlapping(tmp.as_ptr(), x8 as *mut u8, kind.sret_size())
                };
            }
            cpu.x[0] = x8;
        }
        FsPathCallKind::PathSret | FsPathCallKind::StringSret => {
            // `hostcall.c:2115-2125`: path/string via sret. A name
            // matching both kinds lands here as PathSret (32 bytes),
            // per the classifier's precedence and C's ternary.
            let mut tmp = [0u8; SRET_TMP_SIZE];
            let _ = host_call(
                host_fn,
                tmp.as_mut_ptr() as c_long,
                x0 as c_long,
                x1 as c_long,
                x2 as c_long,
                x3 as c_long,
                x4 as c_long,
                ptr::null_mut(),
                0,
            );
            if str_obj_ok(x0) {
                // SAFETY: same object converted above; host layout now.
                unsafe { str_a2c(x0 as *mut u8) }
            }
            if conv_x1 {
                // SAFETY: same object converted above; host layout now.
                unsafe { str_a2c(x1 as *mut u8) }
            }
            if x8 != 0 {
                // SAFETY: `x8` is the guest sret destination; C
                // copies `sz` bytes, then converts the string at
                // result+0 (path's embedded string or the string).
                unsafe {
                    ptr::copy_nonoverlapping(tmp.as_ptr(), x8 as *mut u8, kind.sret_size())
                };
                unsafe { str_a2c(x8 as *mut u8) }
            }
            cpu.x[0] = x8;
        }
        FsPathCallKind::Plain => {
            // `hostcall.c:2127-2131`: plain call, result in x0.
            let r = host_call(
                host_fn,
                x0 as c_long,
                x1 as c_long,
                x2 as c_long,
                x3 as c_long,
                x4 as c_long,
                x5 as c_long,
                ptr::null_mut(),
                0,
            );
            if str_obj_ok(x0) {
                // SAFETY: same object converted above; host layout now.
                unsafe { str_a2c(x0 as *mut u8) }
            }
            if conv_x1 {
                // SAFETY: same object converted above; host layout now.
                unsafe { str_a2c(x1 as *mut u8) }
            }
            if trace_imports {
                eprintln!(
                    "tl-run: pathcall {} -> {}",
                    String::from_utf8_lossy(name),
                    c_hex_long(r)
                );
            }
            cpu.x[0] = r as u64;
        }
    }
    cpu.pc = strip_pac(x30);
    true
}

/// Dispatch entry wired to the real C globals: the port of the
/// `hostcall.c:2099` block as it runs inside `host_call_dispatch`
/// (see TODO 2 for call-site wiring). `host_fn` is the dispatch's
/// resolved host function pointer (`fn` in C).
pub fn try_handle_fs_path_call(cpu: &mut Cpu, name: &str, host_fn: *mut c_void) -> bool {
    // SAFETY: plain C bool read; a stale value only affects the trace.
    let trace_imports = unsafe { ptr::addr_of!(g_trace_imports).read() };
    let host_call: &HostCallFn = &|fn_ptr: *mut c_void,
                                    a0: c_long,
                                    a1: c_long,
                                    a2: c_long,
                                    a3: c_long,
                                    a4: c_long,
                                    a5: c_long,
                                    stack_args: *mut u64,
                                    n_stack: c_long|
     -> c_long {
        // SAFETY: `tl_host_call` is the C gate (`tl.h:28`); arguments
        // are exactly the values the C block passes.
        unsafe { tl_host_call(fn_ptr, a0, a1, a2, a3, a4, a5, stack_args, n_stack) }
    };
    let strip: &dyn Fn(u64) -> u64 = &|addr: u64| {
        // SAFETY: `strip_pac_impl` is a pure address computation over
        // the C region registry (`tl.h:57`).
        unsafe { strip_pac_impl(addr) }
    };
    try_handle_fs_path_call_with(cpu, name.as_bytes(), host_fn, host_call, strip, trace_imports)
}

/// `try_handle_fs_path_call` against this thread's mirrored `CPU`
/// (the C global `cpu`). The host function cannot re-enter this Rust
/// borrow: in C it runs as native host code with no view of `cpu`.
pub fn try_handle_fs_path_call_current(name: &str, host_fn: *mut c_void) -> bool {
    CPU.with(|cpu| try_handle_fs_path_call(&mut *cpu.borrow_mut(), name, host_fn))
}

// ---------------------------------------------------------------------------
// Tests: classification, remap, string conversion, and the block's
// register/copy/conversion effects against fake host functions. The
// extern-backed entry points are not exercised (no C globals here);
// the `_with` core is the exact code they delegate to.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- fixtures ------------------------------------------------------

    fn classic_short(s: &[u8]) -> [u8; BASIC_STRING_SIZE] {
        assert!(s.len() <= 22);
        let mut b = [0u8; BASIC_STRING_SIZE];
        b[..s.len()].copy_from_slice(s);
        b[23] = s.len() as u8;
        b
    }

    fn alternate_short(s: &[u8]) -> [u8; BASIC_STRING_SIZE] {
        assert!(s.len() <= 22);
        let mut b = [0u8; BASIC_STRING_SIZE];
        b[0] = (s.len() as u8) << 1;
        b[1..1 + s.len()].copy_from_slice(s);
        b
    }

    fn classic_long(data: u64, size: u64, cap: u64) -> [u8; BASIC_STRING_SIZE] {
        let mut b = [0u8; BASIC_STRING_SIZE];
        store_u64(&mut b, 0, data);
        store_u64(&mut b, 8, size);
        store_u64(&mut b, 16, cap | (1u64 << 63));
        b
    }

    /// SAFETY (test helper): `addr`/`len` describe a live test buffer.
    unsafe fn guest_slice<'a>(addr: u64, len: usize) -> &'a [u8] {
        // SAFETY: forwarded from this helper's precondition.
        unsafe { std::slice::from_raw_parts(addr as *const u8, len) }
    }

    /// SAFETY (test helper): `addr`/`len` describe a live test buffer.
    unsafe fn guest_slice_mut<'a>(addr: u64, len: usize) -> &'a mut [u8] {
        // SAFETY: forwarded from this helper's precondition.
        unsafe { std::slice::from_raw_parts_mut(addr as *mut u8, len) }
    }

    fn write_alt_at(addr: u64, s: &[u8]) {
        // SAFETY: test buffers are 24-byte arrays at `addr`.
        unsafe { guest_slice_mut(addr, BASIC_STRING_SIZE) }
            .copy_from_slice(&alternate_short(s));
    }

    fn assert_alt_at(addr: u64, s: &[u8]) {
        // SAFETY: test buffers are 24-byte arrays at `addr`.
        assert_eq!(
            unsafe { guest_slice(addr, BASIC_STRING_SIZE) },
            &alternate_short(s)[..]
        );
    }

    fn cpu_with_regs(
        x0: u64,
        x1: u64,
        x2: u64,
        x3: u64,
        x4: u64,
        x5: u64,
        x8: u64,
        x30: u64,
    ) -> Cpu {
        let mut c = Cpu::new();
        c.x[0] = x0;
        c.x[1] = x1;
        c.x[2] = x2;
        c.x[3] = x3;
        c.x[4] = x4;
        c.x[5] = x5;
        c.x[8] = x8;
        c.x[30] = x30;
        c.pc = 0xDEAD;
        c
    }

    // -- classification ------------------------------------------------

    #[test]
    fn guard_is_required() {
        assert_eq!(classify_fs_path_call(b"10__filenameE"), None);
        assert_eq!(classify_fs_path_call(b"__statusE"), None);
        assert_eq!(classify_fs_path_call_str("_ZNSt3__112basic_string6appendEv"), None);
        assert!(!is_fs_path_call(b"stat"));
        assert!(is_fs_path_call(b"_ZNSt3__fs10filesystem4pathC1Ev"));
    }

    #[test]
    fn status_names_classify_status_sret() {
        let names: &[&[u8]] = &[
            b"_ZNSt3__fs10filesystem8__statusERKNS_4pathERNS_10error_codeE",
            b"_ZNSt3__fs10filesystem16symlink_statusERKNS_4pathERNS_10error_codeE",
        ];
        for n in names {
            assert_eq!(classify_fs_path_call(n), Some(FsPathCallKind::Status), "{n:?}");
            assert_eq!(FsPathCallKind::Status.sret_size(), FILE_STATUS_SIZE);
        }
        // Status wins over path needles, as in C's if-order.
        assert_eq!(
            classify_fs_path_call(b"__fs10filesystem__statusE10__filenameE"),
            Some(FsPathCallKind::Status)
        );
    }

    #[test]
    fn path_sret_names_classify_path() {
        // filename / parent_path / root_directory / extension / stem /
        // root_name / root_path, in mangled-needle spelling.
        let names: &[&[u8]] = &[
            b"_ZNKSt3__fs10filesystem4path10__filenameEv",
            b"_ZNKSt3__fs10filesystem4path13__parent_pathEv",
            b"_ZNKSt3__fs10filesystem4path16__root_directoryEv",
            b"_ZNKSt3__fs10filesystem4path9extensionEv",
            b"_ZNKSt3__fs10filesystem4path4stemEv",
            b"_ZNKSt3__fs10filesystem4path12__root_nameEv",
            b"_ZNKSt3__fs10filesystem4path10root_pathEv",
        ];
        for n in names {
            assert_eq!(classify_fs_path_call(n), Some(FsPathCallKind::PathSret), "{n:?}");
        }
        assert_eq!(FsPathCallKind::PathSret.sret_size(), 32);
        // Path wins over string for the copy size when both needles hit.
        assert_eq!(
            classify_fs_path_call(b"__fs10filesystem10__filenameE6stringB"),
            Some(FsPathCallKind::PathSret)
        );
    }

    #[test]
    fn string_and_plain_names_classify() {
        assert_eq!(
            classify_fs_path_call(b"_ZNKSt3__fs10filesystem4path6stringB5cxx11Ev"),
            Some(FsPathCallKind::StringSret)
        );
        assert_eq!(FsPathCallKind::StringSret.sret_size(), 24);
        assert_eq!(
            classify_fs_path_call(b"_ZNSt3__fs10filesystem4pathC1Ev"),
            Some(FsPathCallKind::Plain)
        );
        assert_eq!(FsPathCallKind::Plain.sret_size(), 0);
        assert!(!FsPathCallKind::Plain.is_sret());
        assert!(FsPathCallKind::Status.is_sret());
    }

    // -- $INODE64 remap --------------------------------------------------

    #[test]
    fn inode64_table_matches_c_verbatim() {
        let expected: [(&str, &str); 11] = [
            ("stat", "stat$INODE64"),
            ("fstat", "fstat$INODE64"),
            ("lstat", "lstat$INODE64"),
            ("fstatat", "fstatat$INODE64"),
            ("stat64", "stat$INODE64"),
            ("fstat64", "fstat$INODE64"),
            ("lstat64", "lstat$INODE64"),
            ("fstatat64", "fstatat$INODE64"),
            ("statfs", "statfs$INODE64"),
            ("fstatfs", "fstatfs$INODE64"),
            ("getfsstat", "getfsstat$INODE64"),
        ];
        assert_eq!(INODE64_REMAP, expected);
        for (from, to) in expected {
            assert_eq!(inode64_remap(from), Some(to));
        }
        assert_eq!(inode64_remap("open"), None);
        // Contract: caller passes the underscore-stripped name (C:73).
        assert_eq!(inode64_remap("_stat"), None);
        assert_eq!(inode64_remap(""), None);
    }

    #[test]
    fn inode64_candidates_mapped_first_then_name() {
        assert_eq!(
            inode64_candidates("stat").collect::<Vec<_>>(),
            ["stat$INODE64", "stat"]
        );
        assert_eq!(
            inode64_candidates("fstatat64").collect::<Vec<_>>(),
            ["fstatat$INODE64", "fstatat64"]
        );
        assert_eq!(inode64_candidates("open").collect::<Vec<_>>(), ["open"]);
        assert_eq!(inode64_candidates("").collect::<Vec<_>>(), [""]);
    }

    // -- basic_string conversion ----------------------------------------

    #[test]
    fn short_string_roundtrip_and_intermediate() {
        let mut b = classic_short(b"/tmp/x");
        str_c2a_bytes(&mut b);
        assert_eq!(b, alternate_short(b"/tmp/x"));
        str_a2c_bytes(&mut b);
        assert_eq!(b, classic_short(b"/tmp/x"));

        let mut empty = [0u8; BASIC_STRING_SIZE];
        str_c2a_bytes(&mut empty);
        assert_eq!(empty, [0u8; BASIC_STRING_SIZE]);
        str_a2c_bytes(&mut empty);
        assert_eq!(empty, [0u8; BASIC_STRING_SIZE]);
    }

    #[test]
    fn long_string_roundtrip_and_intermediate() {
        let data = 0x0000_0001_0000_1000u64;
        let mut b = classic_long(data, 4, 32);
        let original = b;
        str_c2a_bytes(&mut b);
        // w0 = is_long | cap(32) = 33; then size, then data pointer.
        assert_eq!(load_u64(&b, 0), 33);
        assert_eq!(load_u64(&b, 8), 4);
        assert_eq!(load_u64(&b, 16), data);
        str_a2c_bytes(&mut b);
        assert_eq!(b, original);
    }

    #[test]
    fn short_size_clamps_at_22_like_c() {
        let mut b = classic_short(b"0123456789012345678901"); // 22 chars
        b[23] = 30; // bogus classic size above the SSO capacity
        str_c2a_bytes(&mut b);
        assert_eq!(b[0], 22 << 1);
        assert_eq!(&b[1..23], b"0123456789012345678901");
    }

    #[test]
    fn file_status_is_eight_opaque_bytes() {
        assert_eq!(std::mem::size_of::<FileStatus>(), FILE_STATUS_SIZE);
    }

    // -- handler: plain branch -------------------------------------------

    #[test]
    fn plain_call_converts_x0_and_x1_and_returns_host_value() {
        let mut buf0 = classic_short(b"/tmp/x");
        let mut buf1 = classic_short(b"ab");
        let p0 = buf0.as_mut_ptr() as u64;
        let p1 = buf1.as_mut_ptr() as u64;
        let mut cpu = cpu_with_regs(p0, p1, 0x2222, 0x3333, 0x4444, 0x5555, 0x6666, 0xFFFF_0000_0000_1000);
        let calls: RefCell<Vec<[c_long; 6]>> = RefCell::new(Vec::new());
        let host: &HostCallFn = &|_f: *mut c_void,
                                   a0: c_long,
                                   a1: c_long,
                                   a2: c_long,
                                   a3: c_long,
                                   a4: c_long,
                                   a5: c_long,
                                   stack: *mut u64,
                                   n: c_long|
         -> c_long {
            assert!(stack.is_null() && n == 0);
            calls.borrow_mut().push([a0, a1, a2, a3, a4, a5]);
            // Host sees alternate layout at both path/string args.
            assert_alt_at(a0 as u64, b"/tmp/x");
            assert_alt_at(a1 as u64, b"ab");
            write_alt_at(a0 as u64, b"zz");
            write_alt_at(a1 as u64, b"cd");
            0x1234
        };
        // ERKS present, no sret needle: plain branch with conv_x1.
        let handled = try_handle_fs_path_call_with(
            &mut cpu,
            b"_ZNSt3__fs10filesystem4pathC1ERKS_Ev",
            ptr::null_mut(),
            host,
            &|a: u64| a & 0x0000_FFFF_FFFF_FFFF,
            false,
        );
        assert!(handled);
        assert_eq!(buf0, classic_short(b"zz"));
        assert_eq!(buf1, classic_short(b"cd"));
        assert_eq!(cpu.x[0], 0x1234);
        assert_eq!(cpu.pc, 0x1000);
        // Plain branch passes x0..=x5 through unchanged.
        assert_eq!(
            calls.borrow()[0],
            [p0 as c_long, p1 as c_long, 0x2222, 0x3333, 0x4444, 0x5555]
        );
    }

    #[test]
    fn plain_call_same_pointer_converts_once() {
        let mut buf = classic_short(b"hi");
        let p = buf.as_mut_ptr() as u64;
        // x1 == x0: conv_x1 is false, so no double conversion.
        let mut cpu = cpu_with_regs(p, p, 0, 0, 0, 0, 0, 0x2000);
        let host: &HostCallFn = &|_f: *mut c_void,
                                   a0: c_long,
                                   _a1: c_long,
                                   _a2: c_long,
                                   _a3: c_long,
                                   _a4: c_long,
                                   _a5: c_long,
                                   _stack: *mut u64,
                                   _n: c_long|
         -> c_long {
            assert_alt_at(a0 as u64, b"hi");
            1
        };
        assert!(try_handle_fs_path_call_with(
            &mut cpu,
            b"_ZNSt3__fs10filesystem4pathC1ERKS_Ev",
            ptr::null_mut(),
            host,
            &|a: u64| a,
            false,
        ));
        assert_eq!(buf, classic_short(b"hi"));
        assert_eq!(cpu.x[0], 1);
    }

    #[test]
    fn plain_call_null_x0_skips_conversion() {
        let mut cpu = cpu_with_regs(0, 0, 0, 0, 0, 0, 0, 0x3000);
        let host: &HostCallFn = &|_f: *mut c_void,
                                   a0: c_long,
                                   _a1: c_long,
                                   _a2: c_long,
                                   _a3: c_long,
                                   _a4: c_long,
                                   _a5: c_long,
                                   _stack: *mut u64,
                                   _n: c_long|
         -> c_long {
            assert_eq!(a0, 0);
            7
        };
        assert!(try_handle_fs_path_call_with(
            &mut cpu,
            b"_ZNSt3__fs10filesystem4pathC1Ev",
            ptr::null_mut(),
            host,
            &|a: u64| a,
            false,
        ));
        assert_eq!(cpu.x[0], 7);
        assert_eq!(cpu.pc, 0x3000);
    }

    // -- handler: status sret --------------------------------------------

    #[test]
    fn status_call_copies_8_bytes_and_discards_host_return() {
        let mut buf0 = classic_short(b"/a");
        let mut buf1 = classic_short(b"ec");
        let p0 = buf0.as_mut_ptr() as u64;
        let p1 = buf1.as_mut_ptr() as u64;
        let mut x8buf = [0xEEu8; 16];
        let x8 = x8buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with_regs(p0, p1, 0x2222, 0x3333, 0x4444, 0x5555, x8, 0x4000);
        let host: &HostCallFn = &|_f: *mut c_void,
                                   a0: c_long,
                                   a1: c_long,
                                   a2: c_long,
                                   a3: c_long,
                                   a4: c_long,
                                   a5: c_long,
                                   stack: *mut u64,
                                   n: c_long|
         -> c_long {
            assert!(stack.is_null() && n == 0);
            // Hidden sret temp first, then guest x0..=x4 (x5 dropped).
            assert_eq!([a1, a2, a3, a4, a5], [p0 as c_long, p1 as c_long, 0x2222, 0x3333, 0x4444]);
            assert_alt_at(a1 as u64, b"/a");
            assert_alt_at(a2 as u64, b"ec");
            let tmp = unsafe { guest_slice_mut(a0 as u64, STATUS_TMP_SIZE) };
            for (i, byte) in tmp.iter_mut().enumerate() {
                *byte = 0x10 + i as u8;
            }
            write_alt_at(a1 as u64, b"bb");
            999 // must be discarded by the sret branch
        };
        assert!(try_handle_fs_path_call_with(
            &mut cpu,
            // Synthetic name carrying both __statusE and ERKS, to
            // exercise conv_x1 on the status branch.
            b"_ZNSt3__fs10filesystem8__statusERKS_Ev",
            ptr::null_mut(),
            host,
            &|a: u64| a,
            false,
        ));
        // x0 reverted to classic; x1 deliberately NOT reverted (C quirk).
        assert_eq!(buf0, classic_short(b"bb"));
        assert_eq!(buf1, alternate_short(b"ec"));
        // Exactly 8 file_status bytes copied; the rest untouched.
        assert_eq!(&x8buf[..8], &[0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17]);
        assert!(x8buf[8..].iter().all(|&b| b == 0xEE));
        assert_eq!(cpu.x[0], x8);
        assert_eq!(cpu.pc, 0x4000);
    }

    #[test]
    fn status_call_null_x8_still_redirects_x0_to_zero() {
        let mut buf0 = classic_short(b"/a");
        let p0 = buf0.as_mut_ptr() as u64;
        let mut cpu = cpu_with_regs(p0, 0, 0, 0, 0, 0, 0, 0x5000);
        let host: &HostCallFn = &|_f: *mut c_void,
                                   a0: c_long,
                                   _a1: c_long,
                                   _a2: c_long,
                                   _a3: c_long,
                                   _a4: c_long,
                                   _a5: c_long,
                                   _stack: *mut u64,
                                   _n: c_long|
         -> c_long {
            let tmp = unsafe { guest_slice_mut(a0 as u64, STATUS_TMP_SIZE) };
            tmp[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
            42
        };
        assert!(try_handle_fs_path_call_with(
            &mut cpu,
            b"_ZNSt3__fs10filesystem8__statusERKNS_4pathE",
            ptr::null_mut(),
            host,
            &|a: u64| a,
            false,
        ));
        assert_eq!(buf0, classic_short(b"/a"));
        assert_eq!(cpu.x[0], 0);
    }

    // -- handler: path/string sret ----------------------------------------

    #[test]
    fn path_sret_copies_32_bytes_and_converts_result_string() {
        let mut buf0 = classic_short(b"/tmp/f.txt");
        let mut buf1 = classic_short(b"keep");
        let p0 = buf0.as_mut_ptr() as u64;
        let p1 = buf1.as_mut_ptr() as u64;
        let mut x8buf = [0xEEu8; 40];
        let x8 = x8buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with_regs(p0, p1, 0x2222, 0x3333, 0x4444, 0x5555, x8, 0x6000);
        let host: &HostCallFn = &|_f: *mut c_void,
                                   a0: c_long,
                                   a1: c_long,
                                   _a2: c_long,
                                   _a3: c_long,
                                   _a4: c_long,
                                   _a5: c_long,
                                   _stack: *mut u64,
                                   _n: c_long|
         -> c_long {
            assert_alt_at(a1 as u64, b"/tmp/f.txt");
            let tmp = unsafe { guest_slice_mut(a0 as u64, SRET_TMP_SIZE) };
            tmp[..24].copy_from_slice(&alternate_short(b"out"));
            for i in 0..8 {
                tmp[24 + i] = 0xA0 + i as u8;
            }
            tmp[32] = 0xCD; // beyond the 32-byte copy: must not land
            write_alt_at(a1 as u64, b"in2");
            555 // discarded
        };
        assert!(try_handle_fs_path_call_with(
            &mut cpu,
            b"_ZNKSt3__fs10filesystem4path10__filenameEv",
            ptr::null_mut(),
            host,
            &|a: u64| a,
            false,
        ));
        assert_eq!(buf0, classic_short(b"in2"));
        // No ERKS in this name: x1 was never converted or touched.
        assert_eq!(buf1, classic_short(b"keep"));
        assert_eq!(&x8buf[..24], &classic_short(b"out")[..]);
        assert_eq!(&x8buf[24..32], &[0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7]);
        assert!(x8buf[32..].iter().all(|&b| b == 0xEE));
        assert_eq!(cpu.x[0], x8);
    }

    #[test]
    fn string_sret_copies_24_bytes_and_converts_result() {
        let mut buf0 = classic_short(b"abc");
        let p0 = buf0.as_mut_ptr() as u64;
        let mut x8buf = [0xEEu8; 40];
        let x8 = x8buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with_regs(p0, 0, 0, 0, 0, 0, x8, 0x7000);
        let host: &HostCallFn = &|_f: *mut c_void,
                                   a0: c_long,
                                   _a1: c_long,
                                   _a2: c_long,
                                   _a3: c_long,
                                   _a4: c_long,
                                   _a5: c_long,
                                   _stack: *mut u64,
                                   _n: c_long|
         -> c_long {
            let tmp = unsafe { guest_slice_mut(a0 as u64, SRET_TMP_SIZE) };
            tmp[..24].copy_from_slice(&alternate_short(b"s"));
            for i in 0..8 {
                tmp[24 + i] = 0xB0 + i as u8; // beyond 24: must not land
            }
            0
        };
        assert!(try_handle_fs_path_call_with(
            &mut cpu,
            b"_ZNKSt3__fs10filesystem4path6stringB5cxx11Ev",
            ptr::null_mut(),
            host,
            &|a: u64| a,
            false,
        ));
        assert_eq!(&x8buf[..24], &classic_short(b"s")[..]);
        assert!(x8buf[24..].iter().all(|&b| b == 0xEE));
        assert_eq!(cpu.x[0], x8);
    }

    // -- handler: fall-through and trace formatting -------------------------

    #[test]
    fn non_fs_name_falls_through_untouched() {
        let mut cpu = cpu_with_regs(1, 2, 3, 4, 5, 6, 7, 0x8000);
        let before = cpu;
        let host: &HostCallFn = &|_f: *mut c_void,
                                   _a0: c_long,
                                   _a1: c_long,
                                   _a2: c_long,
                                   _a3: c_long,
                                   _a4: c_long,
                                   _a5: c_long,
                                   _stack: *mut u64,
                                   _n: c_long|
         -> c_long {
            panic!("host must not be called for non-filesystem names")
        };
        assert!(!try_handle_fs_path_call_with(
            &mut cpu,
            b"_ZNSt3__112basic_string6appendEv",
            ptr::null_mut(),
            host,
            &|a: u64| a,
            false,
        ));
        assert_eq!(cpu, before);
    }

    #[test]
    fn c_hex_long_matches_printf_hash_lx() {
        assert_eq!(c_hex_long(0), "0");
        assert_eq!(c_hex_long(0x10), "0x10");
        assert_eq!(c_hex_long(-1), "0xffffffffffffffff");
    }
}
