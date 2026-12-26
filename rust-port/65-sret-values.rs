//! Slice 65 — sret-returning `std::string` host calls and the
//! `basic_string` member wrapper in `host_call_dispatch`.
//!
//! C sources ported:
//! - `src/hostcall.c:2133-2155` — the sret table: `std::to_string`
//!   overloads (`j`/`i`/`l`/`m`/`x`/`y`), `basic_string::substr`,
//!   `basic_stringbuf::str`, and `error_code::message`. Guest arm64
//!   passes the result object in `x8`; the host SysV ABI wants it as a
//!   hidden first argument, so the call is made with a local temp as
//!   that hidden pointer and every other guest argument shifted by one
//!   (`x0..x4` -> host args 2..6, `x5` dropped, stack args null).
//!   Only the table size (24 bytes here) is copied back to `x8`, and a
//!   24-byte result is converted host-alternate -> guest-classic.
//! - `src/hostcall.c:2156-2173` — the `basic_string<char>`
//!   member-function wrapper: gate substring, `ctor`/`dtor`
//!   classification from the suffix after the first `"EEE"`, `this`
//!   (`x0`) and optional `x1` classic->alternate conversion before the
//!   call and alternate->classic afterwards (with `str_sanity`
//!   probes), skipped asymmetrically for ctors/dtors, and the `at()`
//!   SSO pointer adjustment (`r--` inside `(this, this+24)`).
//! - `src/hostcall.c:1607` — `str_obj_ok` (`a != 0`), ported locally.
//! - Referenced, not ported (another slice owns the bodies; declared
//!   `extern "C"` below, exactly as in C): `str_c2a`
//!   (`hostcall.c:1570-1577`), `str_a2c` (`hostcall.c:1578-1586`),
//!   `str_sanity` (`hostcall.c:1587-1606`). See the layout rationale
//!   in the C comment at `hostcall.c:1565-1569`.
//! - `src/tl.h:28-29` (`tl_host_call`), `tl.h:38` (`g_trace_imports`),
//!   `tl.h:56-58` (`strip_pac`), `tl.h:61-62` (`Cpu` layout, mirrored
//!   locally below). Dispatch context only: this sits in
//!   `host_call_dispatch` after the `std::filesystem` block
//!   (`hostcall.c:2099-2132`, not this slice) and before the generic
//!   fallthrough (`hostcall.c:2174+`); `true` from these handlers maps
//!   to the C `return` after `cpu.pc = strip_pac(cpu.x[30])`.
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - Sret lookup is an exact `strcmp` (no leading-underscore
//!   stripping), first match wins, table order as in C. All nine
//!   entries are 24 bytes, so the `sz == 24` guard on the copy-back
//!   `str_a2c` always fires today; it is kept verbatim.
//! - Sret `conv_this` is `strstr(name, "basic_stringIc") && x0 != 0`
//!   on the *whole* name. Only `substr` matches: `basic_stringbuf::str`
//!   does **not** (`"basic_stringbufIc"` has `buf` between
//!   `basic_string` and `Ic`, and its `this` is a stringbuf, not a
//!   string), and neither do `error_code::message` or the free
//!   `to_string`s. Converted `this` goes classic->alternate before
//!   the call and back after it but *before* the `tmp -> x8` copy;
//!   the copy-back `str_a2c(x8)` is last. The host call's return
//!   value is discarded; `x0 = x8` and `pc = strip_pac(lr)` even
//!   when `x8 == 0` (then nothing is copied or converted back).
//!   The temp is a zeroed 512-byte stack buffer; exactly `sz` bytes
//!   are copied back. The sret block uses no `str_sanity` probes.
//! - Sret runs **before** the basic_string wrapper, so `substr`
//!   (which matches both gates) is handled only as an sret call and
//!   never reaches the member wrapper's `x5`-inclusive call.
//! - Basic-string gate is `strstr` for `"12basic_stringIc..."` (the
//!   `allocator<char>` tail included). The suffix is after the first
//!   `"EEE"` in the *whole* name (`strstr(name,"EEE")+3`), not after
//!   the gate match — preserved, first-`EEE` and all.
//! - `is_ctor`/`is_dtor` are just `suffix[0] == 'C'`/`'D'` (empty
//!   suffix reads the NUL in C: both false). `conv_x1` is
//!   `strstr(suffix,"ERKS") && x1 != x0 && x1 != 0`, computed on the
//!   suffix only, before the call.
//! - Pre-call conversion (skipped entirely for ctors, including a
//!   copy-ctor's `x1` source string, which is passed unconverted):
//!   `str_sanity(x0,"pre-in")` then `str_c2a(x0)` if `x0 != 0`;
//!   likewise `"pre-x1"`/`x1` if `conv_x1`. Sanity always precedes
//!   the conversion it guards (classic layout in, classic out).
//! - Post-call: a ctor `str_a2c(x0)` only (no sanity, no `x1`); a
//!   non-ctor non-dtor `str_a2c`+`"post-in"` on `x0` and
//!   `str_a2c`+`"post-x1"` on `x1` when `conv_x1`; a dtor converts
//!   *nothing* back (the pre-converted objects are left in alternate
//!   layout and destroyed by the host call). The `at()` adjustment
//!   lives in the non-ctor non-dtor branch: suffix starting
//!   `"2atEm"` and `this < r < this+24` (wrapping) => `r -= 1`
//!   (alternate SSO data sits at `this+1`, classic at `this+0`).
//!   The basic-string call is unshifted `tl_host_call(fn,x0..x5,
//!   NULL,0)` and its return becomes `x0` verbatim (adjusted for
//!   `at()`).
//! - Traces mirror C's `g_trace_imports` lines (`sret host call %s
//!   -> x8=%#llx`, `strcall %s -> %#lx`), printed after conversion /
//!   adjustment, before the `x0`/`pc` write-back.
//! - No intentional deviations. The one defensive divergence is in
//!   `classify_basic_string`: a missing `"EEE"` returns `None`
//!   instead of C's null-`strstr` deref — unreachable, since the
//!   gate substring itself ends in `"EEE"`.
//!
//! Integration TODOs:
//! - Deduplicate the local `Cpu` and the `extern "C"` block with the
//!   shared definitions of the earlier slices (01/54/56 pattern);
//!   one `Cpu` must win.
//! - `str_c2a`/`str_a2c`/`str_sanity` are `static` in C
//!   (`hostcall.c:1570,1578,1587`); the string-layout slice must
//!   export them (non-static C or Rust `#[no_mangle]`) and this
//!   slice's extern declarations then link to that one definition.
//! - Call `try_sret_host_call` then `try_basic_string_host_call`
//!   from the `host_call_dispatch` port at the C position (after
//!   the filesystem block, before the generic path), in that order.
//!   Names are matched exactly as passed in (leading underscore
//!   included, no stripping), as C's `strcmp`/`strstr` do here.

use std::ffi::{c_char, c_long, c_void, CStr};
use std::ptr;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// `tl.h:28` — host SysV call trampoline. `stack_args` is null and
    /// `n_stack` 0 at both call sites ported here.
    pub fn tl_host_call(
        func: *mut c_void,
        a0: c_long,
        a1: c_long,
        a2: c_long,
        a3: c_long,
        a4: c_long,
        a5: c_long,
        stack_args: *mut u64,
        n_stack: c_long,
    ) -> c_long;
    /// `tl.h:58` — conditional PAC strip of the link register.
    pub fn strip_pac(a: u64) -> u64;
    /// `hostcall.c:1570` — guest-classic -> host-alternate
    /// `libc++abi` string layout, in place. Body owned by the
    /// string-layout slice (see TODOs).
    pub fn str_c2a(p: *mut u8);
    /// `hostcall.c:1578` — host-alternate -> guest-classic, in place.
    pub fn str_a2c(p: *mut u8);
    /// `hostcall.c:1587` — debug sanity probe; a no-op unless
    /// `TL_STR_SANITY` is set in the C implementation.
    pub fn str_sanity(p: *const u8, tag: *const c_char, func: *const c_char);
    /// `tl.h:38` — gates the two trace lines below.
    pub static mut g_trace_imports: bool;
}

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (`V` renamed `v_overflow`, the C `v[32][2]` renamed `simd`).
/// A fresh value is all-zero, matching the zero-initialised C
/// thread-local. Only `x[0..=5]`, `x[8]` (sret) and `x[30]` (lr)
/// are read or written by this slice.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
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

    /// Link register (`x30` in C).
    #[inline]
    pub fn lr(&self) -> u64 {
        self.x[30]
    }
}

// ---------------------------------------------------------------------------
// Small ported helpers: str_obj_ok (hostcall.c:1607), byte searches
// (C strstr over the NUL-free name bytes), %#llx rendering
// ---------------------------------------------------------------------------

/// Port of `str_obj_ok` (`hostcall.c:1607`): `this`/out pointers from
/// guest code are valid by construction, so this is just non-null.
#[inline]
pub fn str_obj_ok(addr: u64) -> bool {
    addr != 0
}

/// `strstr(haystack, needle) != NULL` over NUL-free byte slices.
fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// First index of `needle` in `haystack` (`strstr` offset), if any.
fn bytes_find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn bytes_starts_with(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack.len() >= prefix.len()
        && haystack
            .iter()
            .zip(prefix.iter())
            .all(|(a, b)| a == b)
}

/// C `printf("%#llx", v)` rendering: `0x…` lowercase, but plain `0`
/// for zero (the `#` flag adds the prefix only for non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

// ---------------------------------------------------------------------------
// The sret table (hostcall.c:2135-2141) and its `conv_this` predicate
// ---------------------------------------------------------------------------

/// One `sret_tab` row: exact mangled name and result size in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SretEntry {
    pub name: &'static str,
    pub size: usize,
}

/// Size of the C stack temp (`unsigned char tmp[512]`): the host
/// writes the alternate-layout result into it; only `entry.size`
/// bytes are copied back to the guest `x8` slot.
pub const SRET_TMP_SIZE: usize = 512;
/// Size of every current `basic_string` result in the table.
pub const BASIC_STRING_OBJECT_SIZE: usize = 24;

/// `sret_tab` (`hostcall.c:2135-2141`), order preserved. The C
/// `{NULL, 0}` terminator row is just the end of the slice here.
pub static SRET_TAB: &[SretEntry] = &[
    SretEntry { name: "_ZNSt3__19to_stringEj", size: 24 },
    SretEntry { name: "_ZNSt3__19to_stringEi", size: 24 },
    SretEntry { name: "_ZNSt3__19to_stringEl", size: 24 },
    SretEntry { name: "_ZNSt3__19to_stringEm", size: 24 },
    SretEntry { name: "_ZNSt3__19to_stringEx", size: 24 },
    SretEntry { name: "_ZNSt3__19to_stringEy", size: 24 },
    SretEntry {
        name: "_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6substrEmm",
        size: 24,
    },
    SretEntry {
        name: "_ZNKSt3__115basic_stringbufIcNS_11char_traitsIcEENS_9allocatorIcEEE3strEv",
        size: 24,
    },
    SretEntry {
        name: "_ZNKSt3__110error_code7messageEv",
        size: 24,
    },
];

/// Exact-`strcmp` table lookup; `None` leaves `cpu` untouched.
pub fn sret_lookup(name: &CStr) -> Option<&'static SretEntry> {
    SRET_TAB
        .iter()
        .find(|entry| entry.name.as_bytes() == name.to_bytes())
}

/// `conv_this` (`hostcall.c:2144`): the *whole* name contains
/// `"basic_stringIc"` and `x0` looks like an object. True only for
/// `basic_string::substr` among the table entries (see header).
pub fn sret_conv_this(name: &[u8], x0: u64) -> bool {
    bytes_contains(name, b"basic_stringIc") && str_obj_ok(x0)
}

// ---------------------------------------------------------------------------
// Sret handler (hostcall.c:2142-2154), core + extern-backed wrapper
// ---------------------------------------------------------------------------

/// Core of the sret block, with the host call, the two layout
/// conversions and `strip_pac` injected so the shifting, copying
/// and ordering can be exercised without C symbols.
///
/// Hidden-pointer shift: the injected `host_call` receives
/// `(host_fn, tmp, x0, x1, x2, x3, x4)` — guest `x5` is dropped and
/// there are no stack args, exactly as at `hostcall.c:2146`. Its
/// return value is discarded, as in C. Returns `true` iff `name`
/// is in `SRET_TAB` (the C `return`), with `x0 = x8` and
/// `pc = strip_pac(lr)` written back; otherwise touches nothing.
pub fn try_sret_host_call_with<H, C, A, S>(
    cpu: &mut Cpu,
    name: &CStr,
    host_fn: *mut c_void,
    host_call: H,
    mut c2a: C,
    mut a2c: A,
    strip_pac_fn: S,
    trace_imports: bool,
) -> bool
where
    H: FnOnce(*mut c_void, u64, u64, u64, u64, u64, u64),
    C: FnMut(*mut u8),
    A: FnMut(*mut u8),
    S: FnOnce(u64) -> u64,
{
    let Some(entry) = sret_lookup(name) else {
        return false;
    };
    let name_bytes = name.to_bytes();
    let conv_this = sret_conv_this(name_bytes, cpu.x[0]);

    // `unsigned char tmp[512]; memset(tmp, 0, sizeof(tmp));`
    let mut tmp = [0u8; SRET_TMP_SIZE];
    if conv_this {
        c2a(cpu.x[0] as *mut u8);
    }
    host_call(
        host_fn,
        tmp.as_mut_ptr() as u64,
        cpu.x[0],
        cpu.x[1],
        cpu.x[2],
        cpu.x[3],
        cpu.x[4],
    );
    if conv_this {
        a2c(cpu.x[0] as *mut u8);
    }
    if cpu.x[8] != 0 {
        // SAFETY: `x8` is the guest sret slot (24 writable bytes for
        // every current entry, each `<= SRET_TMP_SIZE`); copying the
        // zeroed temp into it mirrors C's `memcpy` at :2149.
        unsafe {
            ptr::copy_nonoverlapping(tmp.as_ptr(), cpu.x[8] as *mut u8, entry.size);
        }
        if entry.size == BASIC_STRING_OBJECT_SIZE {
            a2c(cpu.x[8] as *mut u8);
        }
    }
    if trace_imports {
        eprintln!(
            "tl-run: sret host call {} -> x8={}",
            name.to_string_lossy(),
            c_hex(cpu.x[8])
        );
    }
    cpu.x[0] = cpu.x[8];
    cpu.pc = strip_pac_fn(cpu.lr());
    true
}

/// Port of the sret block (`hostcall.c:2133-2155`) against the real
/// externs. Returns `true` when `name` was in the table (C handled
/// the call and returned); `false` falls through to the next block.
pub fn try_sret_host_call(cpu: &mut Cpu, name: &CStr, host_fn: *mut c_void) -> bool {
    // SAFETY: plain C bool read; a torn read only affects a diagnostic.
    let trace_imports = unsafe { ptr::addr_of!(g_trace_imports).read() };
    try_sret_host_call_with(
        cpu,
        name,
        host_fn,
        |func: *mut c_void, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64| {
            // C discards this return value (:2146 has no assignment).
            let _ = unsafe {
                tl_host_call(
                    func,
                    a0 as c_long,
                    a1 as c_long,
                    a2 as c_long,
                    a3 as c_long,
                    a4 as c_long,
                    a5 as c_long,
                    ptr::null_mut(),
                    0,
                )
            };
        },
        |p: *mut u8| unsafe { str_c2a(p) },
        |p: *mut u8| unsafe { str_a2c(p) },
        |a: u64| unsafe { strip_pac(a) },
        trace_imports,
    )
}

// ---------------------------------------------------------------------------
// basic_string member wrapper (hostcall.c:2156-2173): classification
// ---------------------------------------------------------------------------

/// Gate substring (`hostcall.c:2156`): `12basic_stringIc` + the
/// `char_traits`/`allocator` mangling tail.
pub const BASIC_STRING_GATE: &str =
    "12basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE";
/// Suffix marker (`hostcall.c:2157`): suffix starts after the first
/// `"EEE"` in the whole name, plus 3.
pub const BASIC_STRING_SUFFIX_MARKER: &[u8] = b"EEE";
/// `at()` mangling prefix checked at `hostcall.c:2169`
/// (`strncmp(suf, "2atEm", 5)`).
pub const AT_MANGLE_PREFIX: &[u8] = b"2atEm";

/// `str_sanity` tags at `hostcall.c:2161-2162,2166-2167`.
pub const TAG_PRE_IN: &str = "pre-in";
pub const TAG_PRE_X1: &str = "pre-x1";
pub const TAG_POST_IN: &str = "post-in";
pub const TAG_POST_X1: &str = "post-x1";

/// Classification of one `basic_string<char>` symbol name, computed
/// exactly as at `hostcall.c:2157-2160`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BasicStringClassification<'a> {
    /// Bytes after the first `"EEE"` (`suf` in C).
    pub suffix: &'a [u8],
    /// `suffix[0] == 'C'` (C1/C2…; empty suffix reads NUL: false).
    pub is_ctor: bool,
    /// `suffix[0] == 'D'` (D1/D2…).
    pub is_dtor: bool,
    /// `strstr(suffix, "ERKS") && x1 != x0 && x1 != 0`.
    pub conv_x1: bool,
}

/// Gate + suffix classification, or `None` when the gate substring
/// is absent (C falls through untouched). `x0`/`x1` are the guest
/// registers as read *before* the host call, as in C.
pub fn classify_basic_string<'a>(
    name: &'a [u8],
    x0: u64,
    x1: u64,
) -> Option<BasicStringClassification<'a>> {
    if !bytes_contains(name, BASIC_STRING_GATE.as_bytes()) {
        return None;
    }
    // Unreachable-`None` guard: the gate itself ends in "EEE", so
    // C's `strstr(name, "EEE") + 3` cannot be null here (see header).
    let marker = bytes_find(name, BASIC_STRING_SUFFIX_MARKER)?;
    let suffix = &name[marker + 3..];
    Some(BasicStringClassification {
        suffix,
        is_ctor: suffix.first() == Some(&b'C'),
        is_dtor: suffix.first() == Some(&b'D'),
        conv_x1: bytes_contains(suffix, b"ERKS") && x1 != x0 && str_obj_ok(x1),
    })
}

/// The `at()` SSO adjustment (`hostcall.c:2169`): alternate-layout
/// SSO data sits at `this+1`, classic at `this+0`, so a returned
/// pointer strictly inside `(this, this+24)` (wrapping) drops by
/// one byte. Both boundary values are returned unchanged.
pub fn adjust_at_return(suffix: &[u8], r: u64, this: u64) -> u64 {
    if bytes_starts_with(suffix, AT_MANGLE_PREFIX)
        && r > this
        && r < this.wrapping_add(BASIC_STRING_OBJECT_SIZE as u64)
    {
        r.wrapping_sub(1)
    } else {
        r
    }
}

// ---------------------------------------------------------------------------
// basic_string member wrapper, core + extern-backed wrapper
// ---------------------------------------------------------------------------

/// Core of the wrapper at `hostcall.c:2156-2173`, with the host
/// call, conversions, sanity probes and `strip_pac` injected.
///
/// The injected `host_call` receives the unshifted guest arguments
/// `(host_fn, x0, x1, x2, x3, x4, x5)` and returns the host result
/// as `u64` (the C `long` bit pattern). Returns `true` iff the
/// gate matched (C handled the call and returned).
pub fn try_basic_string_host_call_with<H, C, A, SA, S>(
    cpu: &mut Cpu,
    name: &CStr,
    host_fn: *mut c_void,
    host_call: H,
    mut c2a: C,
    mut a2c: A,
    mut sanity: SA,
    strip_pac_fn: S,
    trace_imports: bool,
) -> bool
where
    H: FnOnce(*mut c_void, u64, u64, u64, u64, u64, u64) -> u64,
    C: FnMut(*mut u8),
    A: FnMut(*mut u8),
    SA: FnMut(*const u8, &'static str, &CStr),
    S: FnOnce(u64) -> u64,
{
    let name_bytes = name.to_bytes();
    let Some(info) = classify_basic_string(name_bytes, cpu.x[0], cpu.x[1]) else {
        return false;
    };

    if !info.is_ctor {
        if str_obj_ok(cpu.x[0]) {
            sanity(cpu.x[0] as *const u8, TAG_PRE_IN, name);
            c2a(cpu.x[0] as *mut u8);
        }
        if info.conv_x1 {
            sanity(cpu.x[1] as *const u8, TAG_PRE_X1, name);
            c2a(cpu.x[1] as *mut u8);
        }
    }

    let mut r = host_call(
        host_fn,
        cpu.x[0],
        cpu.x[1],
        cpu.x[2],
        cpu.x[3],
        cpu.x[4],
        cpu.x[5],
    );

    if info.is_ctor {
        if str_obj_ok(cpu.x[0]) {
            a2c(cpu.x[0] as *mut u8);
        }
    } else if !info.is_dtor {
        if str_obj_ok(cpu.x[0]) {
            a2c(cpu.x[0] as *mut u8);
            sanity(cpu.x[0] as *const u8, TAG_POST_IN, name);
        }
        if info.conv_x1 {
            a2c(cpu.x[1] as *mut u8);
            sanity(cpu.x[1] as *const u8, TAG_POST_X1, name);
        }
        r = adjust_at_return(info.suffix, r, cpu.x[0]);
    }
    // Dtor: deliberately no conversion back (see header comment).

    if trace_imports {
        eprintln!(
            "tl-run: strcall {} -> {}",
            name.to_string_lossy(),
            c_hex(r)
        );
    }
    cpu.x[0] = r;
    cpu.pc = strip_pac_fn(cpu.lr());
    true
}

/// C-string pointer for one of the four sanity tags. The core only
/// ever passes `TAG_PRE_IN`/`TAG_PRE_X1`/`TAG_POST_IN`/`TAG_POST_X1`;
/// anything else maps to the empty string.
fn tag_c_ptr(tag: &str) -> *const c_char {
    let bytes: &[u8] = match tag {
        "pre-in" => b"pre-in\0",
        "pre-x1" => b"pre-x1\0",
        "post-in" => b"post-in\0",
        "post-x1" => b"post-x1\0",
        _ => b"\0",
    };
    bytes.as_ptr().cast::<c_char>()
}

/// Port of the `basic_string<char>` wrapper (`hostcall.c:2156-2173`)
/// against the real externs. Returns `true` when the gate matched
/// (C handled the call and returned).
pub fn try_basic_string_host_call(cpu: &mut Cpu, name: &CStr, host_fn: *mut c_void) -> bool {
    // SAFETY: plain C bool read; a torn read only affects a diagnostic.
    let trace_imports = unsafe { ptr::addr_of!(g_trace_imports).read() };
    try_basic_string_host_call_with(
        cpu,
        name,
        host_fn,
        |func: *mut c_void, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64| {
            let r = unsafe {
                tl_host_call(
                    func,
                    a0 as c_long,
                    a1 as c_long,
                    a2 as c_long,
                    a3 as c_long,
                    a4 as c_long,
                    a5 as c_long,
                    ptr::null_mut(),
                    0,
                )
            };
            r as u64
        },
        |p: *mut u8| unsafe { str_c2a(p) },
        |p: *mut u8| unsafe { str_a2c(p) },
        |p: *const u8, tag: &'static str, func: &CStr| unsafe {
            str_sanity(p, tag_c_ptr(tag), func.as_ptr());
        },
        |a: u64| unsafe { strip_pac(a) },
        trace_imports,
    )
}

// ---------------------------------------------------------------------------
// Tests: cores with injected host call / conversions / probes.
// Injected conversions only record (pointer, order); they do not
// transform bytes, so copy-back assertions read the raw temp bytes.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::CString;
    use std::rc::Rc;

    const SUBSTR_NAME: &str =
        "_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6substrEmm";
    const STRINGBUF_STR_NAME: &str =
        "_ZNKSt3__115basic_stringbufIcNS_11char_traitsIcEENS_9allocatorIcEEE3strEv";
    const ERROR_CODE_MESSAGE_NAME: &str = "_ZNKSt3__110error_code7messageEv";
    const BASIC_STRING_PREFIX: &str =
        "_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE";

    /// Simulated strip: high tag bits dropped (the real `strip_pac`
    /// is conditional on `in_regions`; injected here).
    fn fake_strip(a: u64) -> u64 {
        a & 0x0000_FFFF_FFFF_FFFF
    }

    fn cpu_with(args: &[u64]) -> Cpu {
        let mut cpu = Cpu::new();
        for (i, v) in args.iter().enumerate() {
            cpu.x[i] = *v;
        }
        cpu.x[30] = 0x1234_0000_0000_2000;
        cpu
    }

    fn recorder() -> Rc<RefCell<Vec<String>>> {
        Rc::new(RefCell::new(Vec::new()))
    }

    // -- pure classification / table tests -------------------------------

    #[test]
    fn sret_table_is_exact_and_all_24_bytes() {
        for entry in SRET_TAB {
            let name = CString::new(entry.name).unwrap();
            assert_eq!(sret_lookup(&name).map(|e| e.size), Some(24), "{}", entry.name);
        }
        assert_eq!(SRET_TAB.len(), 9);
        // Exact strcmp: no leading-underscore stripping, no prefixes.
        for miss in [
            "ZNSt3__19to_stringEi",
            "_ZNSt3__19to_stringEi ",
            "_ZNSt3__19to_stringEPKc",
            "",
        ] {
            let name = CString::new(miss).unwrap();
            assert!(sret_lookup(&name).is_none(), "{miss:?}");
        }
    }

    #[test]
    fn sret_conv_this_only_substr_matches() {
        // x0 != 0 throughout: the predicate is purely the substring.
        assert!(sret_conv_this(SUBSTR_NAME.as_bytes(), 0x1000));
        // Preserved quirk: "basic_stringbufIc" does not contain
        // "basic_stringIc" (`buf` intervenes).
        assert!(!sret_conv_this(STRINGBUF_STR_NAME.as_bytes(), 0x1000));
        assert!(!sret_conv_this(ERROR_CODE_MESSAGE_NAME.as_bytes(), 0x1000));
        assert!(!sret_conv_this(b"_ZNSt3__19to_stringEi", 0x1000));
        // And a null x0 suppresses even substr.
        assert!(!sret_conv_this(SUBSTR_NAME.as_bytes(), 0));
    }

    #[test]
    fn substr_matches_both_gates_so_sret_shadows_member_wrapper() {
        assert!(sret_lookup(&CString::new(SUBSTR_NAME).unwrap()).is_some());
        let info = classify_basic_string(SUBSTR_NAME.as_bytes(), 0x1000, 0x2000)
            .expect("substr also matches the basic_string gate");
        assert_eq!(info.suffix, &b"6substrEmm"[..]);
        assert!(!info.is_ctor && !info.is_dtor && !info.conv_x1);
    }

    #[test]
    fn classify_uses_first_eee_in_whole_name() {
        // Preserved quirk: suffix is after the first "EEE" anywhere,
        // even one preceding the gate match.
        let quirky = b"EEE12basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE2atEm";
        let info = classify_basic_string(quirky, 0x1000, 0x2000).unwrap();
        assert!(bytes_starts_with(info.suffix, b"12basic_string"));
        assert!(!info.is_ctor && !info.is_dtor);
        // Empty suffix (name ends at the gate's EEE): C reads NUL.
        let bare = BASIC_STRING_PREFIX.as_bytes();
        let info = classify_basic_string(bare, 0x1000, 0).unwrap();
        assert!(info.suffix.is_empty() && !info.is_ctor && !info.is_dtor);
        // No gate: no classification.
        assert!(classify_basic_string(b"_ZNSt3__19to_stringEi", 1, 2).is_none());
        assert!(classify_basic_string(b"", 1, 2).is_none());
    }

    #[test]
    fn classify_ctor_dtor_and_conv_x1() {
        let ctor_name = format!("{BASIC_STRING_PREFIX}C1ERKS_");
        let info = classify_basic_string(ctor_name.as_bytes(), 0x1000, 0x2000).unwrap();
        assert!(info.is_ctor && !info.is_dtor && info.conv_x1);

        let dtor_name = format!("{BASIC_STRING_PREFIX}D1Ev");
        let info = classify_basic_string(dtor_name.as_bytes(), 0x1000, 0x2000).unwrap();
        assert!(!info.is_ctor && info.is_dtor && !info.conv_x1);

        // conv_x1 guards: x1 == x0 alias, and x1 == 0, both suppress.
        let assign_name = format!("{BASIC_STRING_PREFIX}aSERKS_");
        let info = classify_basic_string(assign_name.as_bytes(), 0x1000, 0x1000).unwrap();
        assert!(!info.conv_x1);
        let info = classify_basic_string(assign_name.as_bytes(), 0x1000, 0).unwrap();
        assert!(!info.conv_x1);
        let info = classify_basic_string(assign_name.as_bytes(), 0x1000, 0x2000).unwrap();
        assert!(info.conv_x1 && !info.is_ctor && !info.is_dtor);
    }

    #[test]
    fn adjust_at_return_boundaries() {
        let this = 0x10_0000u64;
        let at = b"2atEm";
        assert_eq!(adjust_at_return(at, this, this), this);
        assert_eq!(adjust_at_return(at, this + 1, this), this);
        assert_eq!(adjust_at_return(at, this + 23, this), this + 22);
        assert_eq!(adjust_at_return(at, this + 24, this), this + 24);
        assert_eq!(adjust_at_return(at, this - 1, this), this - 1);
        assert_eq!(adjust_at_return(at, this + 0x1000, this), this + 0x1000);
        // Different overload / unrelated suffix: untouched.
        assert_eq!(adjust_at_return(b"2atEj", this + 5, this), this + 5);
        assert_eq!(adjust_at_return(b"4sizeEv", this + 5, this), this + 5);
        assert_eq!(adjust_at_return(b"", this + 5, this), this + 5);
    }

    // -- sret handler tests ----------------------------------------------

    #[test]
    fn sret_to_string_shifts_args_and_copies_back() {
        let log = recorder();
        let args_seen = recorder();
        let mut dst = [0u8; 24];
        let dst_ptr = dst.as_mut_ptr() as u64;
        let mut cpu = cpu_with(&[0x1234, 0xAAAA, 0xBBBB, 0xCCCC, 0xDDDD, 0xEEEE]);
        cpu.x[8] = dst_ptr;
        let name = CString::new("_ZNSt3__19to_stringEi").unwrap();

        let host_log = log.clone();
        let host_args = args_seen.clone();
        let handled = try_sret_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            move |_f: *mut c_void, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64| {
                host_log.borrow_mut().push("call".to_string());
                host_args
                    .borrow_mut()
                    .push(format!("{a0:x},{a1:x},{a2:x},{a3:x},{a4:x},{a5:x}"));
                // C temp is zeroed 512 bytes; fake asserts that, then
                // writes an alternate-layout marker pattern 1..=24.
                let tmp = a0 as *const u8;
                for i in 0..SRET_TMP_SIZE {
                    assert_eq!(unsafe { tmp.add(i).read() }, 0, "tmp[{i}] zeroed");
                }
                for i in 0..24u8 {
                    unsafe { (a0 as *mut u8).add(i as usize).write(i + 1) };
                }
            },
            |p: *mut u8| -> () {
                let _ = p;
                panic!("to_string must not convert this")
            },
            {
                let log = log.clone();
                move |p: *mut u8| log.borrow_mut().push(format!("a2c:{:x}", p as u64))
            },
            fake_strip,
            false,
        );

        assert!(handled);
        // a0 is the temp; a1..a5 are guest x0..x4. Guest x5 (0xEEEE)
        // is dropped by the hidden-pointer shift.
        let seen = args_seen.borrow().clone();
        assert_eq!(seen.len(), 1);
        let parts: Vec<&str> = seen[0].split(',').collect();
        assert_eq!(parts.len(), 6);
        assert!(parts[0] != "0");
        assert_eq!(parts[1], "1234");
        assert_eq!(parts[2], "aaaa");
        assert_eq!(parts[3], "bbbb");
        assert_eq!(parts[4], "cccc");
        assert_eq!(parts[5], "dddd");
        // No this conversion; copy-back a2c(dst) only.
        assert_eq!(
            log.borrow().clone(),
            vec![
                "call".to_string(),
                format!("a2c:{dst_ptr:x}"),
            ]
        );
        let expected: Vec<u8> = (1..=24u8).collect();
        assert_eq!(&dst[..], &expected[..]);
        assert_eq!(cpu.x[0], dst_ptr);
        assert_eq!(cpu.pc, 0x2000);
    }

    #[test]
    fn sret_substr_converts_this_around_call() {
        let log = recorder();
        let mut this_buf = [0u8; 24];
        let mut dst = [0u8; 24];
        let this_ptr = this_buf.as_mut_ptr() as u64;
        let dst_ptr = dst.as_mut_ptr() as u64;
        let mut cpu = cpu_with(&[this_ptr, 3, 4, 0xC0FFEE, 0xF00D, 0xBAD]);
        cpu.x[8] = dst_ptr;
        let name = CString::new(SUBSTR_NAME).unwrap();

        let host_log = log.clone();
        let handled = try_sret_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            move |_f: *mut c_void, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64| {
                host_log.borrow_mut().push("call".to_string());
                assert!(a0 != 0);
                assert_eq!(a1, this_ptr);
                assert_eq!((a2, a3), (3, 4));
                assert_eq!((a4, a5), (0xC0FFEE, 0xF00D));
            },
            {
                let log = log.clone();
                move |p: *mut u8| log.borrow_mut().push(format!("c2a:{:x}", p as u64))
            },
            {
                let log = log.clone();
                move |p: *mut u8| log.borrow_mut().push(format!("a2c:{:x}", p as u64))
            },
            fake_strip,
            false,
        );

        assert!(handled);
        // Order: c2a(this) -> host -> a2c(this) -> copy+c2a dst (host
        // wrote nothing, so dst stays all-zero).
        assert_eq!(
            log.borrow().clone(),
            vec![
                format!("c2a:{this_ptr:x}"),
                "call".to_string(),
                format!("a2c:{this_ptr:x}"),
                format!("a2c:{dst_ptr:x}"),
            ]
        );
        assert_eq!(cpu.x[0], dst_ptr);
        assert_eq!(cpu.pc, 0x2000);
    }

    #[test]
    fn sret_stringbuf_str_and_error_code_do_not_convert_this() {
        for mangled in [STRINGBUF_STR_NAME, ERROR_CODE_MESSAGE_NAME] {
            let log = recorder();
            let mut this_buf = [0u8; 24];
            let mut dst = [0u8; 24];
            let this_ptr = this_buf.as_mut_ptr() as u64;
            let dst_ptr = dst.as_mut_ptr() as u64;
            let mut cpu = cpu_with(&[this_ptr, 0, 0, 0, 0, 0]);
            cpu.x[8] = dst_ptr;
            let name = CString::new(mangled).unwrap();

            let host_log = log.clone();
            let handled = try_sret_host_call_with(
                &mut cpu,
                &name,
                ptr::null_mut(),
                move |_f: *mut c_void,
                      _a0: u64,
                      a1: u64,
                      _a2: u64,
                      _a3: u64,
                      _a4: u64,
                      _a5: u64| {
                    host_log.borrow_mut().push("call".to_string());
                    assert_eq!(a1, this_ptr);
                },
                |_p: *mut u8| -> () { panic!("this must not be converted here") },
                {
                    let log = log.clone();
                    move |p: *mut u8| log.borrow_mut().push(format!("a2c:{:x}", p as u64))
                },
                fake_strip,
                false,
            );

            assert!(handled, "{mangled}");
            assert_eq!(
                log.borrow().clone(),
                vec!["call".to_string(), format!("a2c:{dst_ptr:x}")],
                "{mangled}"
            );
            assert_eq!(cpu.x[0], dst_ptr);
        }
    }

    #[test]
    fn sret_null_x8_skips_copyback_but_still_returns() {
        let log = recorder();
        let mut this_buf = [0u8; 24];
        let this_ptr = this_buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with(&[this_ptr, 1, 2, 3, 4, 5]);
        cpu.x[8] = 0;
        let name = CString::new(SUBSTR_NAME).unwrap();

        let host_log = log.clone();
        let handled = try_sret_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            move |_f: *mut c_void,
                  _a0: u64,
                  _a1: u64,
                  _a2: u64,
                  _a3: u64,
                  _a4: u64,
                  _a5: u64| {
                host_log.borrow_mut().push("call".to_string());
            },
            {
                let log = log.clone();
                move |p: *mut u8| log.borrow_mut().push(format!("c2a:{:x}", p as u64))
            },
            {
                let log = log.clone();
                move |p: *mut u8| log.borrow_mut().push(format!("a2c:{:x}", p as u64))
            },
            fake_strip,
            false,
        );

        assert!(handled);
        assert_eq!(
            log.borrow().clone(),
            vec![
                format!("c2a:{this_ptr:x}"),
                "call".to_string(),
                format!("a2c:{this_ptr:x}"),
            ]
        );
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, 0x2000);
    }

    #[test]
    fn sret_unhandled_name_touches_nothing() {
        let mut cpu = cpu_with(&[1, 2, 3, 4, 5, 6]);
        cpu.x[8] = 0x9000;
        let name = CString::new("_ZNSt3__19to_stringEPKc").unwrap();
        let handled = try_sret_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            |_f: *mut c_void,
             _a0: u64,
             _a1: u64,
             _a2: u64,
             _a3: u64,
             _a4: u64,
             _a5: u64| -> () { panic!("host must not be called") },
            |_p: *mut u8| -> () { panic!("must not convert") },
            |_p: *mut u8| -> () { panic!("must not convert") },
            |_a: u64| -> u64 { panic!("must not strip") },
            false,
        );
        assert!(!handled);
        assert_eq!(cpu.x[0], 1);
        assert_eq!(cpu.x[8], 0x9000);
        assert_eq!(cpu.pc, 0x1234_0000_0000_2000);
    }

    // -- basic_string member wrapper tests -------------------------------

    struct BasicRig {
        log: Rc<RefCell<Vec<String>>>,
    }

    impl BasicRig {
        fn new() -> Self {
            Self { log: recorder() }
        }
        fn c2a(&self) -> impl FnMut(*mut u8) {
            let log = self.log.clone();
            move |p: *mut u8| log.borrow_mut().push(format!("c2a:{:x}", p as u64))
        }
        fn a2c(&self) -> impl FnMut(*mut u8) {
            let log = self.log.clone();
            move |p: *mut u8| log.borrow_mut().push(format!("a2c:{:x}", p as u64))
        }
        fn sanity(&self) -> impl FnMut(*const u8, &'static str, &CStr) {
            let log = self.log.clone();
            move |p: *const u8, tag: &'static str, _f: &CStr| {
                log.borrow_mut().push(format!("sanity:{tag}:{:x}", p as u64))
            }
        }
        fn host(
            &self,
            ret: u64,
        ) -> impl FnOnce(*mut c_void, u64, u64, u64, u64, u64, u64) -> u64 {
            let log = self.log.clone();
            move |_f: *mut c_void, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64| {
                log.borrow_mut()
                    .push(format!("call:{a0:x},{a1:x},{a2:x},{a3:x},{a4:x},{a5:x}"));
                ret
            }
        }
        fn entries(&self) -> Vec<String> {
            self.log.borrow().clone()
        }
    }

    #[test]
    fn basic_member_with_erks_arg_converts_this_and_x1() {
        let rig = BasicRig::new();
        let mut this_buf = [0u8; 24];
        let mut x1_buf = [0u8; 24];
        let this_ptr = this_buf.as_mut_ptr() as u64;
        let x1_ptr = x1_buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with(&[this_ptr, x1_ptr, 10, 20, 30, 40]);
        let name = CString::new(format!("{BASIC_STRING_PREFIX}aSERKS_")).unwrap();

        let handled = try_basic_string_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            rig.host(this_ptr),
            rig.c2a(),
            rig.a2c(),
            rig.sanity(),
            fake_strip,
            false,
        );

        assert!(handled);
        assert_eq!(
            rig.entries(),
            vec![
                format!("sanity:pre-in:{this_ptr:x}"),
                format!("c2a:{this_ptr:x}"),
                format!("sanity:pre-x1:{x1_ptr:x}"),
                format!("c2a:{x1_ptr:x}"),
                format!("call:{this_ptr:x},{x1_ptr:x},a,14,1e,28"),
                format!("a2c:{this_ptr:x}"),
                format!("sanity:post-in:{this_ptr:x}"),
                format!("a2c:{x1_ptr:x}"),
                format!("sanity:post-x1:{x1_ptr:x}"),
            ]
        );
        assert_eq!(cpu.x[0], this_ptr);
        assert_eq!(cpu.pc, 0x2000);
    }

    #[test]
    fn basic_ctor_skips_pre_and_x1_back_conversion() {
        // Preserved C asymmetry: even a copy-ctor (ERKS in suffix)
        // converts nothing pre-call and only str_a2c(this) after.
        let rig = BasicRig::new();
        let mut this_buf = [0u8; 24];
        let mut x1_buf = [0u8; 24];
        let this_ptr = this_buf.as_mut_ptr() as u64;
        let x1_ptr = x1_buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with(&[this_ptr, x1_ptr, 0, 0, 0, 0]);
        let name = CString::new(format!("{BASIC_STRING_PREFIX}C1ERKS_")).unwrap();

        let handled = try_basic_string_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            rig.host(this_ptr),
            rig.c2a(),
            rig.a2c(),
            rig.sanity(),
            fake_strip,
            false,
        );

        assert!(handled);
        assert_eq!(
            rig.entries(),
            vec![
                format!("call:{this_ptr:x},{x1_ptr:x},0,0,0,0"),
                format!("a2c:{this_ptr:x}"),
            ]
        );
        assert_eq!(cpu.x[0], this_ptr);
        assert_eq!(cpu.pc, 0x2000);
    }

    #[test]
    fn basic_dtor_pre_converts_but_never_converts_back() {
        let rig = BasicRig::new();
        let mut this_buf = [0u8; 24];
        let this_ptr = this_buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with(&[this_ptr, 0xDEAD, 0, 0, 0, 0]);
        let name = CString::new(format!("{BASIC_STRING_PREFIX}D1Ev")).unwrap();

        let handled = try_basic_string_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            rig.host(42),
            rig.c2a(),
            rig.a2c(),
            rig.sanity(),
            fake_strip,
            false,
        );

        assert!(handled);
        assert_eq!(
            rig.entries(),
            vec![
                format!("sanity:pre-in:{this_ptr:x}"),
                format!("c2a:{this_ptr:x}"),
                format!("call:{this_ptr:x},dead,0,0,0,0"),
            ]
        );
        assert_eq!(cpu.x[0], 42);
        assert_eq!(cpu.pc, 0x2000);
    }

    #[test]
    fn basic_at_adjusts_sso_return_by_one() {
        let rig = BasicRig::new();
        let mut this_buf = [0u8; 24];
        let this_ptr = this_buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with(&[this_ptr, 5, 0, 0, 0, 0]);
        let name = CString::new(format!("{BASIC_STRING_PREFIX}2atEm")).unwrap();

        let handled = try_basic_string_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            rig.host(this_ptr + 1),
            rig.c2a(),
            rig.a2c(),
            rig.sanity(),
            fake_strip,
            false,
        );

        assert!(handled);
        assert_eq!(
            rig.entries(),
            vec![
                format!("sanity:pre-in:{this_ptr:x}"),
                format!("c2a:{this_ptr:x}"),
                format!("call:{this_ptr:x},5,0,0,0,0"),
                format!("a2c:{this_ptr:x}"),
                format!("sanity:post-in:{this_ptr:x}"),
            ]
        );
        // Alternate SSO offset +1 becomes classic +0.
        assert_eq!(cpu.x[0], this_ptr);
    }

    #[test]
    fn basic_null_this_and_aliased_x1_skip_their_conversions() {
        // x0 == 0: no pre-in/post-in; x1 (ERKS, distinct) still both ways.
        let rig = BasicRig::new();
        let mut x1_buf = [0u8; 24];
        let x1_ptr = x1_buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with(&[0, x1_ptr, 0, 0, 0, 0]);
        let name = CString::new(format!("{BASIC_STRING_PREFIX}aSERKS_")).unwrap();
        let handled = try_basic_string_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            rig.host(7),
            rig.c2a(),
            rig.a2c(),
            rig.sanity(),
            fake_strip,
            false,
        );
        assert!(handled);
        assert_eq!(
            rig.entries(),
            vec![
                format!("sanity:pre-x1:{x1_ptr:x}"),
                format!("c2a:{x1_ptr:x}"),
                format!("call:0,{x1_ptr:x},0,0,0,0"),
                format!("a2c:{x1_ptr:x}"),
                format!("sanity:post-x1:{x1_ptr:x}"),
            ]
        );
        assert_eq!(cpu.x[0], 7);

        // x1 == x0: conv_x1 false, exactly one conversion pair.
        let rig = BasicRig::new();
        let mut buf = [0u8; 24];
        let ptr = buf.as_mut_ptr() as u64;
        let mut cpu = cpu_with(&[ptr, ptr, 0, 0, 0, 0]);
        let handled = try_basic_string_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            rig.host(ptr),
            rig.c2a(),
            rig.a2c(),
            rig.sanity(),
            fake_strip,
            false,
        );
        assert!(handled);
        assert_eq!(
            rig.entries(),
            vec![
                format!("sanity:pre-in:{ptr:x}"),
                format!("c2a:{ptr:x}"),
                format!("call:{ptr:x},{ptr:x},0,0,0,0"),
                format!("a2c:{ptr:x}"),
                format!("sanity:post-in:{ptr:x}"),
            ]
        );
    }

    #[test]
    fn basic_unhandled_name_touches_nothing() {
        let mut cpu = cpu_with(&[1, 2, 3, 4, 5, 6]);
        let name = CString::new("_ZNSt3__19to_stringEi").unwrap();
        let handled = try_basic_string_host_call_with(
            &mut cpu,
            &name,
            ptr::null_mut(),
            |_f: *mut c_void,
             _a0: u64,
             _a1: u64,
             _a2: u64,
             _a3: u64,
             _a4: u64,
             _a5: u64| -> u64 { panic!("host must not be called") },
            |_p: *mut u8| -> () { panic!("must not convert") },
            |_p: *mut u8| -> () { panic!("must not convert") },
            |_p: *const u8, _t: &'static str, _n: &CStr| -> () {
                panic!("must not sanity")
            },
            |_a: u64| -> u64 { panic!("must not strip") },
            false,
        );
        assert!(!handled);
        assert_eq!(cpu.x[0], 1);
        assert_eq!(cpu.x[5], 6);
        assert_eq!(cpu.pc, 0x1234_0000_0000_2000);
    }
}
