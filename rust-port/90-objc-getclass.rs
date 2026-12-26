//! Slice 90: ObjC `objc_getClass`, `objc_alloc`/`objc_alloc_init`, and
//! `class_createInstance`/`object_create` import intercepts in the guest
//! host-call dispatch.
//!
//! C sources ported (all in `src/hostcall.c` unless noted):
//! - `:1983-2004` — `objc_alloc` / `_objc_alloc` / `objc_alloc_init` /
//!   `_objc_alloc_init` intercept: guest-class gate via the class's
//!   `ro` name, `guest_alloc_instance`, and — for `alloc_init` only —
//!   the guest `init` call.
//! - `:2005-2015` — `object_create` / `class_createInstance` (and
//!   `_`-prefixed spellings) intercept: guest-class gate, allocation
//!   via `guest_alloc_instance` (mirror-or-calloc, see below).
//! - `:2016-2021` — `_objc_getClass` / `objc_getClass` intercept:
//!   `guest_class_lookup` on the guest name string, fallthrough to
//!   the generic host call on a miss.
//! - `:380-383` — `guest_class_lookup` (referenced as a stub; the
//!   registry `g_gclasses` at `:352-353` stays C-owned for now).
//! - `:648-663` — `guest_alloc_instance` (referenced as a stub): if
//!   the class chain reaches a host superclass
//!   (`tl_mirror_guest_super`, `:573-582`), allocate through the
//!   mirror class (`tl_mirror_class_for`, `:583-645`) with the host
//!   `class_createInstance`; otherwise `calloc(1, isz)` with
//!   `isz = ro.instance_size` clamped to >= 8 and the isa word set
//!   to the guest class.
//! - `:384-390` — `guest_read_objc_str`, ported below (the alloc
//!   intercept's ro-name gate depends on its exact acceptance rule).
//! - `:1560-1564` — `dl_read_guest_str`, ported below (the
//!   `objc_getClass` name read).
//! - `:408` — `GuestMethodInfo`; `:438-458` — `guest_lookup_method2`
//!   and `:502-509` (`guest_call_imp`, via `:465-501`) referenced as
//!   stubs for the `alloc_init` guest `init` call.
//! - `src/tl.h:61` — `Cpu` layout; `tl.h:53-58` — `in_regions`,
//!   `rd_mem`, `strip_pac` (all stay C-owned externs here).
//!
//! Semantics preserved from the C (do not "fix" these while
//! integrating):
//! - A `true` return below is C's `return` from `host_call_dispatch`
//!   (`:1635`): result in `cpu.x[0]`, `cpu.pc = strip_pac(cpu.x[30])`.
//!   A `false` return is the C fallthrough: this block leaves the CPU
//!   untouched and the generic tail (`:2174-2194`) calls the host
//!   function with the original arguments. In particular an
//!   `objc_getClass` miss does not write 0 itself — the host
//!   `objc_getClass` reached through the generic call returns NULL,
//!   exactly as the C comment at `:2020` says.
//! - Name matching is exact `strcmp` against both spellings
//!   (`objc_alloc` and `_objc_alloc`, etc.). Near-misses such as
//!   `objc_alloc_initX` never enter the block at all, even though
//!   the C `strstr(name, "alloc_init")` test inside would match.
//!   That `strstr` is preserved literally in `try_objc_alloc`.
//! - Guest-class gates short-circuit in C order. `objc_alloc`:
//!   `kc != 0`, `in_regions(kc, 40)`, `ro = rd_mem(kc+32, 8) != 0`,
//!   `in_regions(ro, 32)`, then `guest_read_objc_str(rd_mem(ro+24, 8),
//!   nm[64])` must succeed — the name *contents* are never compared,
//!   only reader success (non-empty printable string) matters.
//!   `class_createInstance` has the same gates minus the name read:
//!   any class with a readable `ro` is treated as guest. Evaluation
//!   order is preserved (no `rd_mem(kc+32)` when `kc` is 0 or
//!   out-of-regions, etc.).
//! - Once the guest gate passes, the intercept is committed even if
//!   allocation fails: a null object is returned (`x[0] = 0`,
//!   `pc = LR`) with no fallthrough to the host class path.
//! - `alloc_init` calls guest `init` only when the object is
//!   non-null, the name contains `alloc_init`, and
//!   `guest_lookup_method2(kc, kc, 0, "init", ...)` both finds a
//!   method and yields a non-null IMP. Then `cpu.x[0]` is set to the
//!   object *before* `guest_call_imp(imp, obj)`, and the dispatch
//!   returns unconditionally afterwards — C discards
//!   `guest_call_imp`'s result, and that call itself leaves the
//!   `init` return value in `x[0]` and `pc = strip_pac(x[30])`
//!   (`:489-499`). If `init` is missing or its IMP is null, the raw
//!   allocated object is returned by the normal commit instead.
//! - `class_createInstance`/`object_create` ignore the second
//!   argument (`extraBytes` in `cpu.x[1]`) entirely on the guest
//!   path; sizing is whatever `guest_alloc_instance` does
//!   (mirror host allocation or `calloc` of `ro.instance_size`).
//! - `objc_getClass` reads the name with `dl_read_guest_str`
//!   (512-byte buffer, first NUL terminates, last byte forced to 0)
//!   with no null/region guard on the pointer — unlike
//!   `guest_read_objc_str`, which refuses null or out-of-region
//!   pointers and strings that are empty or start with a
//!   non-printable byte. A name whose later bytes go non-printable
//!   still "succeeds" in `guest_read_objc_str` (truncated at the bad
//!   byte), so such an `alloc` class is still treated as guest.
//!
//! Integration TODOs:
//! - `guest_alloc_instance`, `guest_lookup_method2` and
//!   `guest_call_imp` are `static` in C, so the `extern "C"`
//!   declarations below are stubs for integration (they become Rust
//!   fns in the same crate, or the C prototypes lose `static`).
//!   Do not expect to link this file standalone against the current
//!   `hostcall.o` for those three symbols. `guest_class_lookup`
//!   (`tl.h:83`) is non-static and links today; its registry storage
//!   stays C-owned until the guest-class-registry slice lands.
//! - The generic host-call tail that handles every `false` return
//!   (variadic marshalling plus `tl_host_call(fn, a0..a5, ...)` at
//!   `:2174-2194`) is another slice; this file only decides
//!   handled-vs-fallthrough and must be called before that tail.
//! - CPU storage: the trait takes `&mut Cpu` (the Rust mirror of the
//!   C `_Thread_local cpu`, `tl.h:61-62`), but the extern
//!   `guest_call_imp` operates on the C thread-local. Unify the CPU
//!   storage at integration (cf. slice 54) so the `alloc_init` call
//!   observes the same registers on both sides.
//! - Names arrive as `&str`: the integration point converts the C
//!   import-name string. (In C the leading-underscore spelling
//!   survives for guest-provided symbols while host imports are
//!   stripped in `resolve_symbol`, hence both spellings above.)
//! - Not ported: the adjacent `-[Class alloc]`/`new` handling
//!   inside `try_msgsend` (`:1155-1169`), which shares
//!   `guest_alloc_instance` and the `init` call but goes through
//!   message dispatch rather than the import-name dispatch.

use std::cell::RefCell;
use std::ffi::{c_char, c_int, CString};

// ---------------------------------------------------------------------------
// Local types and constants (tl.h:61, hostcall.c:408 and the `ro` layout)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (`V` renamed `v_overflow`, the C `v[32][2]` renamed `simd`), as in
/// slice 54. Only `x[0]` (result / class argument) and `x[30]` (LR)
/// are touched by this slice.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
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

/// Mirrors `GuestMethodInfo` (`hostcall.c:408`): a guest IMP address
/// plus its 256-byte type-encoding string. `guest_lookup_method2`
/// writes through a pointer to this in C; the ported lookup fills it
/// by `&mut`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GuestMethodInfo {
    pub imp: u64,
    pub types: [u8; 256],
}
impl Default for GuestMethodInfo {
    fn default() -> Self { Self { imp: 0, types: [0; 256] } }
}

/// Class-object probe size from C's `in_regions(kc, 40)`: the whole
/// leading `objc_class` prefix that must be resident before the
/// `ro` pointer at +32 is read.
pub const GUEST_CLASS_PROBE: u64 = 40;
/// `ro` probe size from C's `in_regions(ro, 32)`.
pub const GUEST_RO_PROBE: u64 = 32;
/// Offset of the `ro` pointer inside a guest class (`rd_mem(kc+32, 8)`).
pub const CLASS_RO_OFFSET: u64 = 32;
/// Offset of the name pointer inside `ro` (`rd_mem(ro+24, 8)`).
pub const RO_NAME_OFFSET: u64 = 24;
/// `char nb[512]` in the `objc_getClass` intercept.
pub const GET_CLASS_NAME_BUF: usize = 512;
/// `char nm[64]` in the `objc_alloc` intercept.
pub const ALLOC_NAME_BUF: usize = 64;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// `memory.c:125` — is `[addr, addr+size)` inside one guest
    /// region? (C `_Bool`; `bool` has the same repr, as in slice 54.)
    fn in_regions(addr: u64, size: u64) -> bool;
    /// `memory.c:153` — validated guest read of `size` (1, 2, 4 or 8)
    /// bytes, zero-extended. C takes `int size`.
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `memory.c:181` — conditional PAC strip (see slice 54).
    fn strip_pac_impl(a: u64) -> u64;

    /// `hostcall.c:380` — linear `strcmp` over the guest-class
    /// registry; 0 when the name is not a guest class. Non-static in
    /// C (`tl.h:83`); the registry storage stays C-owned.
    fn guest_class_lookup(name: *const c_char) -> u64;
    /// `hostcall.c:648` — **stub**: `static` in C. Mirror or
    /// `calloc` allocation of a guest-class instance (see the module
    /// docs); implemented by the mirror/alloc slice at integration.
    fn guest_alloc_instance(gklass: u64) -> u64;
    /// `hostcall.c:438` — **stub**: `static` in C. Walks the class
    /// chain (plus categories) for `selname`; returns C-truthy when
    /// found with `*out` filled, and may set `*host_super_out` to the
    /// first host superclass where the walk ended.
    fn guest_lookup_method2(
        start_node: u64,
        kc_class: u64,
        class_method: c_int,
        selname: *const c_char,
        out: *mut GuestMethodInfo,
        host_super_out: *mut u64,
    ) -> c_int;
    /// `hostcall.c:502` — **stub**: `static` in C. Calls a guest IMP
    /// with the current register file (`:465-501`): on return the
    /// IMP's `x[0]`/`x[1]`/vector results are back in the CPU and
    /// `pc = strip_pac(x[30])`.
    fn guest_call_imp(imp: u64, recv: u64) -> c_int;
}

// ---------------------------------------------------------------------------
// Dependencies: the C helpers this slice needs, behind one trait so the
// intercept cores can be tested without the C registry/runtime.
// ---------------------------------------------------------------------------

/// Everything the three intercepts read or call. The production
/// implementation is [`ExternObjcDeps`]; tests substitute a fake
/// guest memory. Signatures mirror the C helpers:
/// `guest_lookup_init` is `guest_lookup_method2(kc, kc, 0, "init", ..)`
/// exactly as the `objc_alloc_init` intercept calls it, and
/// `guest_call_imp` takes the CPU explicitly (the ported form of
/// the C thread-local register file; see TODOs).
pub trait ObjcDeps {
    fn in_regions(&mut self, addr: u64, size: u64) -> bool;
    fn rd_mem(&mut self, addr: u64, size: u64) -> u64;
    fn guest_alloc_instance(&mut self, gklass: u64) -> u64;
    /// `name` is the class name without its terminating NUL, exactly
    /// the `strcmp` operand in C.
    fn guest_class_lookup(&mut self, name: &[u8]) -> u64;
    /// Finds the guest `init` instance method on `kc`. Returns the C
    /// truthiness; the caller still checks `out.imp != 0`, as C does.
    fn guest_lookup_init(&mut self, kc: u64, out: &mut GuestMethodInfo) -> bool;
    /// Calls guest IMP `imp` with receiver `recv` against `cpu`.
    /// The result register state is left in `cpu`; like C, callers
    /// here ignore success/failure.
    fn guest_call_imp(&mut self, cpu: &mut Cpu, imp: u64, recv: u64);
    fn strip_pac(&mut self, a: u64) -> u64;
}

/// Production [`ObjcDeps`] forwarding to the C helpers declared
/// above.
pub struct ExternObjcDeps;

impl ObjcDeps for ExternObjcDeps {
    fn in_regions(&mut self, addr: u64, size: u64) -> bool {
        // SAFETY: plain integer arguments, as in C.
        unsafe { in_regions(addr, size) }
    }

    fn rd_mem(&mut self, addr: u64, size: u64) -> u64 {
        // SAFETY: callers pass sizes 1 or 8, as in C; the cast to
        // C `int` is exact for those.
        unsafe { rd_mem(addr, size as c_int) }
    }

    fn guest_alloc_instance(&mut self, gklass: u64) -> u64 {
        // SAFETY: `gklass` has already passed the guest-class gates.
        unsafe { guest_alloc_instance(gklass) }
    }

    fn guest_class_lookup(&mut self, name: &[u8]) -> u64 {
        // The slice handed in never contains an interior NUL (it
        // ends at the first NUL of the guest string), so the Err
        // arm is unreachable from `try_objc_get_class`; it maps a
        // hypothetical interior NUL to a miss (0) defensively.
        match CString::new(name) {
            Ok(cs) => {
                // SAFETY: `cs` is a valid NUL-terminated string for
                // the duration of the call.
                unsafe { guest_class_lookup(cs.as_ptr()) }
            }
            Err(_) => 0,
        }
    }

    fn guest_lookup_init(&mut self, kc: u64, out: &mut GuestMethodInfo) -> bool {
        let mut host_super: u64 = 0;
        let sel = b"init\0";
        // SAFETY: `out` points to a valid `GuestMethodInfo` and
        // `host_super` to a valid `u64` for the call; `sel` is a
        // NUL-terminated literal.
        let found = unsafe {
            guest_lookup_method2(
                kc,
                kc,
                0,
                sel.as_ptr() as *const c_char,
                out as *mut GuestMethodInfo,
                &mut host_super as *mut u64,
            )
        };
        found != 0
    }

    fn guest_call_imp(&mut self, _cpu: &mut Cpu, imp: u64, recv: u64) {
        // C's `guest_call_imp` works on the C thread-local CPU; the
        // Rust `cpu` mirror is unified with it at integration (see
        // TODOs), so the extern call intentionally passes neither.
        // SAFETY: `imp` is a guest IMP found by the lookup above.
        let _ = unsafe { guest_call_imp(imp, recv) };
    }

    fn strip_pac(&mut self, a: u64) -> u64 {
        // SAFETY: plain integer argument, as in C.
        unsafe { strip_pac_impl(a) }
    }
}

// ---------------------------------------------------------------------------
// Ported guest-string readers (hostcall.c:384-390, :1560-1564)
// ---------------------------------------------------------------------------

/// Port of `guest_read_objc_str` (`:384-390`). Returns `i > 0` in
/// C terms: a non-null, in-region pointer whose first byte is
/// printable ASCII (32..=126) and whose string ends at a NUL, at a
/// non-printable byte (success, truncated), or at the buffer limit.
/// On the early refusals (null/out-of-region pointer, non-printable
/// first byte) the buffer is left untouched, exactly as C returns
/// before writing `buf[bufsz-1] = 0`. An empty `buf` is refused
/// here (C would write `buf[-1]`; every caller passes 64 or 512).
pub fn guest_read_objc_str<D>(ptr: u64, buf: &mut [u8], deps: &mut D) -> bool
where
    D: ObjcDeps + ?Sized,
{
    if ptr == 0 || !deps.in_regions(ptr, 1) {
        return false;
    }
    if buf.is_empty() {
        return false;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let c = deps.rd_mem(ptr.wrapping_add(i as u64), 1) as u8;
        if c == 0 {
            buf[i] = 0;
            break;
        }
        if !(32..=126).contains(&c) {
            if i == 0 {
                return false;
            }
            buf[i] = 0;
            break;
        }
        buf[i] = c;
        i += 1;
    }
    buf[buf.len() - 1] = 0;
    i > 0
}

/// Port of `dl_read_guest_str` (`:1560-1564`): copy guest bytes
/// until a NUL (copied too, then stop) or the buffer fills; the
/// last buffer byte is then forced to 0, truncating an unterminated
/// string. No pointer validation, as in C. An empty `buf` is a
/// no-op here (C would write `buf[-1]`; callers pass 512+).
pub fn dl_read_guest_str<D>(ptr: u64, buf: &mut [u8], deps: &mut D)
where
    D: ObjcDeps + ?Sized,
{
    if buf.is_empty() {
        return;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let c = deps.rd_mem(ptr.wrapping_add(i as u64), 1) as u8;
        buf[i] = c;
        if c == 0 {
            break;
        }
        i += 1;
    }
    buf[buf.len() - 1] = 0;
}

// ---------------------------------------------------------------------------
// Name matching (exact strcmp sets from :1983, :2005, :2016)
// ---------------------------------------------------------------------------

/// `objc_alloc` / `_objc_alloc` / `objc_alloc_init` /
/// `_objc_alloc_init` (`:1983`).
pub fn is_objc_alloc_name(name: &str) -> bool {
    matches!(
        name,
        "objc_alloc" | "_objc_alloc" | "objc_alloc_init" | "_objc_alloc_init"
    )
}

/// `object_create` / `_object_create` / `class_createInstance` /
/// `_class_createInstance` (`:2005`).
pub fn is_create_instance_name(name: &str) -> bool {
    matches!(
        name,
        "object_create"
            | "_object_create"
            | "class_createInstance"
            | "_class_createInstance"
    )
}

/// `_objc_getClass` / `objc_getClass` (`:2016`).
pub fn is_objc_get_class_name(name: &str) -> bool {
    matches!(name, "_objc_getClass" | "objc_getClass")
}

// ---------------------------------------------------------------------------
// Intercept cores. `true` = handled (C `return`), `false` = fall
// through to the generic host call with the CPU untouched.
// ---------------------------------------------------------------------------

/// C's handled-return commit: `cpu.x[0] = val; cpu.pc =
/// strip_pac(cpu.x[30])`. (`x[0]` and `x[30]` are distinct fields,
/// so the assignment order is unobservable.)
fn commit_return<D>(cpu: &mut Cpu, val: u64, deps: &mut D)
where
    D: ObjcDeps + ?Sized,
{
    cpu.x[0] = val;
    let lr = cpu.x[30];
    cpu.pc = deps.strip_pac(lr);
}

/// The shared guest-class gate (`:1985-1988` / `:2007-2009`):
/// non-null class in regions for 40 bytes, with a non-null `ro` in
/// regions for 32 bytes. Short-circuits in C order — `rd_mem` is
/// only called when the class itself passes.
fn guest_class_ro<D>(kc: u64, deps: &mut D) -> Option<u64>
where
    D: ObjcDeps + ?Sized,
{
    if kc == 0 || !deps.in_regions(kc, GUEST_CLASS_PROBE) {
        return None;
    }
    let ro = deps.rd_mem(kc.wrapping_add(CLASS_RO_OFFSET), 8);
    if ro == 0 || !deps.in_regions(ro, GUEST_RO_PROBE) {
        return None;
    }
    Some(ro)
}

/// `objc_getClass` intercept (`:2016-2021`). Both spellings; on a
/// guest-registry hit the guest class is returned, on a miss the
/// dispatch falls through to the generic host call untouched.
pub fn try_objc_get_class<D>(cpu: &mut Cpu, name: &str, deps: &mut D) -> bool
where
    D: ObjcDeps + ?Sized,
{
    if !is_objc_get_class_name(name) {
        return false;
    }
    let mut nb = [0u8; GET_CLASS_NAME_BUF];
    let name_ptr = cpu.x[0];
    dl_read_guest_str(name_ptr, &mut nb, deps);
    let end = nb.iter().position(|&b| b == 0).unwrap_or(nb.len());
    let kc = deps.guest_class_lookup(&nb[..end]);
    if kc == 0 {
        return false;
    }
    commit_return(cpu, kc, deps);
    true
}

/// `objc_alloc` / `objc_alloc_init` intercept (`:1983-2004`). The
/// guest gate additionally requires a readable `ro` name string
/// (`guest_read_objc_str` success; contents unused). For
/// `alloc_init` names with a live object, the guest `init` IMP (if
/// found) runs with `x[0]` preset to the object and its result
/// stands; otherwise the raw object is committed.
pub fn try_objc_alloc<D>(cpu: &mut Cpu, name: &str, deps: &mut D) -> bool
where
    D: ObjcDeps + ?Sized,
{
    if !is_objc_alloc_name(name) {
        return false;
    }
    let kc = cpu.x[0];
    let Some(ro) = guest_class_ro(kc, deps) else {
        return false;
    };
    let ro_name_ptr = deps.rd_mem(ro.wrapping_add(RO_NAME_OFFSET), 8);
    let mut nm = [0u8; ALLOC_NAME_BUF];
    if !guest_read_objc_str(ro_name_ptr, &mut nm, deps) {
        return false;
    }
    let obj = deps.guest_alloc_instance(kc);
    if obj != 0 && name.contains("alloc_init") {
        // C leaves `mi` uninitialised but short-circuits on the
        // lookup result before reading `mi.imp`; the zero default
        // here is therefore equivalent.
        let mut mi = GuestMethodInfo::default();
        if deps.guest_lookup_init(kc, &mut mi) && mi.imp != 0 {
            cpu.x[0] = obj;
            deps.guest_call_imp(cpu, mi.imp, obj);
            return true;
        }
    }
    commit_return(cpu, obj, deps);
    true
}

/// `class_createInstance` / `object_create` intercept
/// (`:2005-2015`). No `ro`-name requirement and no `init` call;
/// the extra-bytes argument is ignored on the guest path. The
/// mirror-or-calloc allocation itself is `guest_alloc_instance`.
pub fn try_class_create_instance<D>(cpu: &mut Cpu, name: &str, deps: &mut D) -> bool
where
    D: ObjcDeps + ?Sized,
{
    if !is_create_instance_name(name) {
        return false;
    }
    let kc = cpu.x[0];
    if guest_class_ro(kc, deps).is_none() {
        return false;
    }
    let obj = deps.guest_alloc_instance(kc);
    commit_return(cpu, obj, deps);
    true
}

/// All three intercepts in C dispatch order (`:1983`, `:2005`,
/// `:2016`). The name sets are disjoint, so at most one fires;
/// `false` means "continue with the generic host call".
pub fn try_objc_intercepts<D>(cpu: &mut Cpu, name: &str, deps: &mut D) -> bool
where
    D: ObjcDeps + ?Sized,
{
    try_objc_alloc(cpu, name, deps)
        || try_class_create_instance(cpu, name, deps)
        || try_objc_get_class(cpu, name, deps)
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

/// [`try_objc_intercepts`] against this thread's mirrored CPU and
/// the C helpers, for the `host_call_dispatch` call site.
pub fn try_objc_intercepts_current(name: &str) -> bool {
    CPU.with(|cpu| {
        let mut cpu = cpu.borrow_mut();
        let mut deps = ExternObjcDeps;
        try_objc_intercepts(&mut cpu, name, &mut deps)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const KC: u64 = 0x1_0000;
    const RO: u64 = 0x1_1000;
    const NAME_PTR: u64 = 0x1_2000;
    const OBJ: u64 = 0x5EED_0000;
    const LR_TAGGED: u64 = 0x1234_0000_0001_0000;
    const LR_STRIPPED: u64 = 0x0000_0000_0001_0000;
    const INIT_IMP: u64 = 0x7777;
    const INIT_RESULT: u64 = 0xBEEF;

    /// Fake guest memory + recording deps. `strip_pac` is the plain
    /// 48-bit mask, enough to prove the commit path consults it.
    #[derive(Default)]
    struct FakeDeps {
        regions: Vec<(u64, u64)>,
        bytes: BTreeMap<u64, u8>,
        classes: Vec<(Vec<u8>, u64)>,
        alloc_result: u64,
        alloc_calls: Vec<u64>,
        lookup_calls: Vec<Vec<u8>>,
        init_found: bool,
        init_imp: u64,
        init_lookup_calls: Vec<u64>,
        // (imp, recv, cpu.x[0] observed at entry)
        call_imp_calls: Vec<(u64, u64, u64)>,
        call_imp_result: u64,
        rd_calls: usize,
        in_regions_calls: usize,
        strip_calls: Vec<u64>,
    }

    impl FakeDeps {
        fn add_region(&mut self, lo: u64, hi: u64) {
            self.regions.push((lo, hi));
        }
        fn put_bytes(&mut self, addr: u64, data: &[u8]) {
            for (i, b) in data.iter().enumerate() {
                self.bytes.insert(addr + i as u64, *b);
            }
        }
        fn put_u64(&mut self, addr: u64, v: u64) {
            self.put_bytes(addr, &v.to_le_bytes());
        }
        /// A guest class at `KC` with `ro` at `RO` whose name pointer
        /// targets `name_bytes` at `NAME_PTR` (all in regions).
        fn with_guest_class(name_bytes: &[u8]) -> Self {
            let mut d = FakeDeps::default();
            d.add_region(KC, KC + 0x1000);
            d.add_region(RO, RO + 0x1000);
            d.add_region(NAME_PTR, NAME_PTR + 0x1000);
            d.put_u64(KC + CLASS_RO_OFFSET, RO);
            d.put_u64(RO + RO_NAME_OFFSET, NAME_PTR);
            d.put_bytes(NAME_PTR, name_bytes);
            d
        }
    }

    impl ObjcDeps for FakeDeps {
        fn in_regions(&mut self, addr: u64, size: u64) -> bool {
            self.in_regions_calls += 1;
            match addr.checked_add(size) {
                Some(end) => {
                    end >= addr
                        && self
                            .regions
                            .iter()
                            .any(|&(lo, hi)| lo <= addr && end <= hi)
                }
                None => false,
            }
        }
        fn rd_mem(&mut self, addr: u64, size: u64) -> u64 {
            self.rd_calls += 1;
            let mut v = 0u64;
            for i in 0..size {
                let b = self.bytes.get(&(addr + i)).copied().unwrap_or(0);
                v |= (b as u64) << (8 * i);
            }
            v
        }
        fn guest_alloc_instance(&mut self, gklass: u64) -> u64 {
            self.alloc_calls.push(gklass);
            self.alloc_result
        }
        fn guest_class_lookup(&mut self, name: &[u8]) -> u64 {
            self.lookup_calls.push(name.to_vec());
            self.classes
                .iter()
                .find(|(n, _)| n.as_slice() == name)
                .map(|&(_, k)| k)
                .unwrap_or(0)
        }
        fn guest_lookup_init(&mut self, kc: u64, out: &mut GuestMethodInfo) -> bool {
            self.init_lookup_calls.push(kc);
            if self.init_found {
                out.imp = self.init_imp;
                true
            } else {
                false
            }
        }
        fn guest_call_imp(&mut self, cpu: &mut Cpu, imp: u64, recv: u64) {
            self.call_imp_calls.push((imp, recv, cpu.x[0]));
            cpu.x[0] = self.call_imp_result;
            let lr = cpu.x[30];
            cpu.pc = self.strip_pac(lr);
        }
        fn strip_pac(&mut self, a: u64) -> u64 {
            self.strip_calls.push(a);
            a & 0x0000_FFFF_FFFF_FFFF
        }
    }

    fn cpu_with(x0: u64) -> Cpu {
        let mut c = Cpu::new();
        c.x[0] = x0;
        c.x[30] = LR_TAGGED;
        c.pc = 0xDEAD;
        c
    }

    fn assert_committed(cpu: &Cpu, val: u64) {
        assert_eq!(cpu.x[0], val);
        assert_eq!(cpu.pc, LR_STRIPPED);
    }

    // -- name sets -----------------------------------------------------

    #[test]
    fn name_sets_are_exact_both_spellings() {
        for n in ["objc_alloc", "_objc_alloc", "objc_alloc_init", "_objc_alloc_init"] {
            assert!(is_objc_alloc_name(n), "{n}");
        }
        for n in ["object_create", "_object_create", "class_createInstance", "_class_createInstance"] {
            assert!(is_create_instance_name(n), "{n}");
        }
        for n in ["objc_getClass", "_objc_getClass"] {
            assert!(is_objc_get_class_name(n), "{n}");
        }
        // Near-misses are rejected by the exact gate (C strcmp),
        // including ones containing "alloc_init" as a substring.
        for n in [
            "objc_alloc_initX",
            "_objc_alloc_init2",
            "objc_allocinit",
            "objc_getClassList",
            "objc_getclass",
            "class_createinstance",
            "objectCreated",
            "alloc",
            "_objc_alloc ",
            "",
        ] {
            assert!(!is_objc_alloc_name(n), "{n}");
            assert!(!is_create_instance_name(n), "{n}");
            assert!(!is_objc_get_class_name(n), "{n}");
        }
    }

    // -- objc_getClass ---------------------------------------------------

    #[test]
    fn get_class_hit_both_spellings_commits_guest_class() {
        for name in ["objc_getClass", "_objc_getClass"] {
            let mut d = FakeDeps::default();
            d.put_bytes(NAME_PTR, b"Widget\0trailing");
            d.classes.push((b"Widget".to_vec(), KC));
            let mut cpu = cpu_with(NAME_PTR);
            assert!(try_objc_get_class(&mut cpu, name, &mut d), "{name}");
            assert_committed(&cpu, KC);
            assert_eq!(d.lookup_calls, vec![b"Widget".to_vec()]);
        }
    }

    #[test]
    fn get_class_miss_falls_through_with_cpu_untouched() {
        let mut d = FakeDeps::default();
        d.put_bytes(NAME_PTR, b"Nope\0");
        let mut cpu = cpu_with(NAME_PTR);
        let before = cpu;
        assert!(!try_objc_get_class(&mut cpu, "objc_getClass", &mut d));
        assert_eq!(cpu, before);
        assert_eq!(d.lookup_calls, vec![b"Nope".to_vec()]);
        assert!(d.strip_calls.is_empty());
    }

    #[test]
    fn get_class_nonmatching_name_never_reads_or_looks_up() {
        let mut d = FakeDeps::default();
        let mut cpu = cpu_with(NAME_PTR);
        let before = cpu;
        assert!(!try_objc_get_class(&mut cpu, "objc_getClassList", &mut d));
        assert_eq!(cpu, before);
        assert_eq!(d.rd_calls, 0);
        assert!(d.lookup_calls.is_empty());
    }

    #[test]
    fn get_class_long_name_truncates_at_buffer_limit() {
        // No NUL within 512 bytes: dl_read_guest_str fills 511 bytes
        // and forces the last byte to 0, so strcmp sees 511 bytes.
        let mut d = FakeDeps::default();
        d.put_bytes(NAME_PTR, &[b'A'; 600]);
        let long_class = vec![b'A'; GET_CLASS_NAME_BUF - 1];
        d.classes.push((long_class.clone(), KC));
        let mut cpu = cpu_with(NAME_PTR);
        assert!(try_objc_get_class(&mut cpu, "_objc_getClass", &mut d));
        assert_committed(&cpu, KC);
        assert_eq!(d.lookup_calls, vec![long_class]);
    }

    // -- objc_alloc --------------------------------------------------------

    #[test]
    fn alloc_guest_class_returns_object_without_init_lookup() {
        for name in ["objc_alloc", "_objc_alloc"] {
            let mut d = FakeDeps::with_guest_class(b"Widget\0");
            d.alloc_result = OBJ;
            let mut cpu = cpu_with(KC);
            assert!(try_objc_alloc(&mut cpu, name, &mut d), "{name}");
            assert_committed(&cpu, OBJ);
            assert_eq!(d.alloc_calls, vec![KC]);
            assert!(d.init_lookup_calls.is_empty(), "plain alloc must not look up init");
            assert!(d.call_imp_calls.is_empty());
        }
    }

    #[test]
    fn alloc_init_runs_guest_init_with_x0_preset() {
        for name in ["objc_alloc_init", "_objc_alloc_init"] {
            let mut d = FakeDeps::with_guest_class(b"Widget\0");
            d.alloc_result = OBJ;
            d.init_found = true;
            d.init_imp = INIT_IMP;
            d.call_imp_result = INIT_RESULT;
            let mut cpu = cpu_with(KC);
            assert!(try_objc_alloc(&mut cpu, name, &mut d), "{name}");
            assert_eq!(d.init_lookup_calls, vec![KC]);
            // x[0] preset to the object before the guest call; the
            // IMP's return value and its pc=strip_pac(LR) stand.
            assert_eq!(d.call_imp_calls, vec![(INIT_IMP, OBJ, OBJ)]);
            assert_eq!(cpu.x[0], INIT_RESULT);
            assert_eq!(cpu.pc, LR_STRIPPED);
            assert_eq!(d.strip_calls, vec![LR_TAGGED]);
        }
    }

    #[test]
    fn alloc_init_without_init_returns_raw_object() {
        let mut d = FakeDeps::with_guest_class(b"Widget\0");
        d.alloc_result = OBJ;
        d.init_found = false;
        let mut cpu = cpu_with(KC);
        assert!(try_objc_alloc(&mut cpu, "objc_alloc_init", &mut d));
        assert_committed(&cpu, OBJ);
        assert_eq!(d.init_lookup_calls, vec![KC]);
        assert!(d.call_imp_calls.is_empty());
    }

    #[test]
    fn alloc_init_with_null_imp_returns_raw_object() {
        let mut d = FakeDeps::with_guest_class(b"Widget\0");
        d.alloc_result = OBJ;
        d.init_found = true;
        d.init_imp = 0;
        let mut cpu = cpu_with(KC);
        assert!(try_objc_alloc(&mut cpu, "_objc_alloc_init", &mut d));
        assert_committed(&cpu, OBJ);
        assert!(d.call_imp_calls.is_empty());
    }

    #[test]
    fn alloc_init_null_object_is_committed_without_init_lookup() {
        let mut d = FakeDeps::with_guest_class(b"Widget\0");
        d.alloc_result = 0;
        d.init_found = true;
        d.init_imp = INIT_IMP;
        let mut cpu = cpu_with(KC);
        assert!(try_objc_alloc(&mut cpu, "objc_alloc_init", &mut d));
        assert_committed(&cpu, 0);
        assert!(d.init_lookup_calls.is_empty());
        assert!(d.call_imp_calls.is_empty());
    }

    fn assert_alloc_fallthrough(d: &mut FakeDeps, kc: u64) {
        let mut cpu = cpu_with(kc);
        let before = cpu;
        assert!(!try_objc_alloc(&mut cpu, "objc_alloc", d));
        assert_eq!(cpu, before);
        assert!(d.alloc_calls.is_empty());
    }

    #[test]
    fn alloc_fallthrough_gates_short_circuit_in_c_order() {
        // kc == 0: not even the region probe runs.
        let mut d = FakeDeps::default();
        assert_alloc_fallthrough(&mut d, 0);
        assert_eq!(d.in_regions_calls, 0);
        assert_eq!(d.rd_calls, 0);

        // kc outside any region (40-byte probe fails): no rd_mem.
        let mut d = FakeDeps::default();
        d.add_region(0x9000, 0xA000);
        assert_alloc_fallthrough(&mut d, KC);
        assert_eq!(d.rd_calls, 0);

        // ro == 0.
        let mut d = FakeDeps::default();
        d.add_region(KC, KC + 0x1000);
        assert_alloc_fallthrough(&mut d, KC);

        // ro outside regions.
        let mut d = FakeDeps::with_guest_class(b"Widget\0");
        d.put_u64(KC + CLASS_RO_OFFSET, 0x9000);
        assert_alloc_fallthrough(&mut d, KC);

        // ro name pointer == 0.
        let mut d = FakeDeps::with_guest_class(b"Widget\0");
        d.put_u64(RO + RO_NAME_OFFSET, 0);
        assert_alloc_fallthrough(&mut d, KC);

        // ro name pointer outside regions.
        let mut d = FakeDeps::with_guest_class(b"Widget\0");
        d.put_u64(RO + RO_NAME_OFFSET, 0x9000);
        assert_alloc_fallthrough(&mut d, KC);

        // Empty ro name (first byte NUL): reader refuses.
        let mut d = FakeDeps::with_guest_class(b"\0");
        assert_alloc_fallthrough(&mut d, KC);

        // Non-printable first name byte: reader refuses.
        let mut d = FakeDeps::with_guest_class(b"\x01Widget\0");
        assert_alloc_fallthrough(&mut d, KC);
    }

    #[test]
    fn alloc_name_bad_byte_later_still_counts_as_guest() {
        // guest_read_objc_str truncates at the bad byte and still
        // succeeds, so the C gate passes (contents never compared).
        let mut d = FakeDeps::with_guest_class(b"Ab\x01cd\0");
        d.alloc_result = OBJ;
        let mut cpu = cpu_with(KC);
        assert!(try_objc_alloc(&mut cpu, "objc_alloc", &mut d));
        assert_committed(&cpu, OBJ);
        assert_eq!(d.alloc_calls, vec![KC]);
    }

    // -- class_createInstance / object_create ----------------------------

    #[test]
    fn create_instance_guest_class_allocates_without_name_check() {
        for name in [
            "object_create",
            "_object_create",
            "class_createInstance",
            "_class_createInstance",
        ] {
            // ro+24 == 0 here (no name pointer stored): alloc would
            // fall through, createInstance must still be handled.
            let mut d = FakeDeps::default();
            d.add_region(KC, KC + 0x1000);
            d.add_region(RO, RO + 0x1000);
            d.put_u64(KC + CLASS_RO_OFFSET, RO);
            d.alloc_result = OBJ;
            let mut cpu = cpu_with(KC);
            cpu.x[1] = 999; // extraBytes: ignored on the guest path
            assert!(try_class_create_instance(&mut cpu, name, &mut d), "{name}");
            assert_committed(&cpu, OBJ);
            assert_eq!(d.alloc_calls, vec![KC]);
            assert!(d.init_lookup_calls.is_empty());
        }
    }

    #[test]
    fn create_instance_null_object_is_committed() {
        let mut d = FakeDeps::with_guest_class(b"Widget\0");
        d.alloc_result = 0;
        let mut cpu = cpu_with(KC);
        assert!(try_class_create_instance(&mut cpu, "class_createInstance", &mut d));
        assert_committed(&cpu, 0);
    }

    #[test]
    fn create_instance_host_class_fallthrough() {
        // Host classes are not in guest regions: fall through.
        let mut d = FakeDeps::default();
        let mut cpu = cpu_with(0x9000);
        let before = cpu;
        assert!(!try_class_create_instance(&mut cpu, "_object_create", &mut d));
        assert_eq!(cpu, before);
        assert!(d.alloc_calls.is_empty());

        // Guest-adjacent class with ro == 0 also falls through.
        let mut d = FakeDeps::default();
        d.add_region(KC, KC + 0x1000);
        let mut cpu = cpu_with(KC);
        assert!(!try_class_create_instance(&mut cpu, "object_create", &mut d));
        assert!(d.alloc_calls.is_empty());
    }

    // -- combined dispatch -------------------------------------------------

    #[test]
    fn combined_dispatch_routes_each_family_and_passes_unknown() {
        let mut d = FakeDeps::with_guest_class(b"Widget\0");
        d.alloc_result = OBJ;
        let mut cpu = cpu_with(KC);
        assert!(try_objc_intercepts(&mut cpu, "objc_alloc", &mut d));
        assert_committed(&cpu, OBJ);

        let mut d = FakeDeps::default();
        d.put_bytes(NAME_PTR, b"Widget\0");
        d.classes.push((b"Widget".to_vec(), KC));
        let mut cpu = cpu_with(NAME_PTR);
        assert!(try_objc_intercepts(&mut cpu, "_objc_getClass", &mut d));
        assert_committed(&cpu, KC);

        let mut d = FakeDeps::default();
        let mut cpu = cpu_with(KC);
        let before = cpu;
        assert!(!try_objc_intercepts(&mut cpu, "free", &mut d));
        assert_eq!(cpu, before);
        assert_eq!(d.rd_calls, 0);
    }

    // -- guest_read_objc_str -------------------------------------------------

    #[test]
    fn read_objc_str_success_and_truncation_rules() {
        let mut d = FakeDeps::default();
        d.add_region(NAME_PTR, NAME_PTR + 0x1000);
        d.put_bytes(NAME_PTR, b"Hello\0ignored");
        let mut buf = [0xEEu8; 64];
        assert!(guest_read_objc_str(NAME_PTR, &mut buf, &mut d));
        assert_eq!(&buf[..6], &b"Hello\0"[..]);
        assert_eq!(buf[63], 0, "last byte forced to 0 as in C");

        // Bad byte after printable prefix: truncated success.
        let mut d = FakeDeps::default();
        d.add_region(NAME_PTR, NAME_PTR + 0x1000);
        d.put_bytes(NAME_PTR, b"ab\x7fcd\0");
        let mut buf = [0xEEu8; 64];
        assert!(guest_read_objc_str(NAME_PTR, &mut buf, &mut d));
        assert_eq!(&buf[..3], &b"ab\0"[..]);

        // Buffer limit: copies bufsz-1 bytes, forces last to 0.
        let mut d = FakeDeps::default();
        d.add_region(NAME_PTR, NAME_PTR + 0x1000);
        d.put_bytes(NAME_PTR, b"abcdef\0");
        let mut buf = [0xEEu8; 4];
        assert!(guest_read_objc_str(NAME_PTR, &mut buf, &mut d));
        assert_eq!(&buf, b"abc\0");
    }

    #[test]
    fn read_objc_str_refusals_leave_buffer_untouched() {
        // Null pointer.
        let mut d = FakeDeps::default();
        let mut buf = [0xEEu8; 64];
        assert!(!guest_read_objc_str(0, &mut buf, &mut d));
        assert_eq!(buf, [0xEEu8; 64]);

        // Out-of-region pointer.
        let mut d = FakeDeps::default();
        let mut buf = [0xEEu8; 64];
        assert!(!guest_read_objc_str(NAME_PTR, &mut buf, &mut d));
        assert_eq!(buf, [0xEEu8; 64]);

        // Empty string (first byte NUL): refused, but the NUL and
        // the forced last byte are written, as in C.
        let mut d = FakeDeps::default();
        d.add_region(NAME_PTR, NAME_PTR + 0x1000);
        d.put_bytes(NAME_PTR, b"\0");
        let mut buf = [0xEEu8; 64];
        assert!(!guest_read_objc_str(NAME_PTR, &mut buf, &mut d));
        assert_eq!(buf[0], 0);
        assert_eq!(buf[63], 0);

        // Non-printable first byte: refused before any write.
        let mut d = FakeDeps::default();
        d.add_region(NAME_PTR, NAME_PTR + 0x1000);
        d.put_bytes(NAME_PTR, b"\x01abc\0");
        let mut buf = [0xEEu8; 64];
        assert!(!guest_read_objc_str(NAME_PTR, &mut buf, &mut d));
        assert_eq!(buf, [0xEEu8; 64]);
    }

    // -- dl_read_guest_str ---------------------------------------------------

    #[test]
    fn dl_read_guest_str_stops_at_nul_and_force_truncates() {
        let mut d = FakeDeps::default();
        d.put_bytes(NAME_PTR, b"abc\0def");
        let mut buf = [0xEEu8; 16];
        dl_read_guest_str(NAME_PTR, &mut buf, &mut d);
        assert_eq!(&buf[..4], &b"abc\0"[..]);
        assert_eq!(buf[15], 0);

        // No NUL in range: first bufsz-1 bytes copied, last forced 0.
        let mut d = FakeDeps::default();
        d.put_bytes(NAME_PTR, b"123456789");
        let mut buf = [0xEEu8; 8];
        dl_read_guest_str(NAME_PTR, &mut buf, &mut d);
        assert_eq!(&buf, b"1234567\0");
    }

    // -- layouts --------------------------------------------------------------

    #[test]
    fn guest_method_info_matches_c_layout() {
        // uint64_t imp + char types[256], no trailing padding needed
        // beyond alignment 8 (264 is already a multiple of 8).
        assert_eq!(std::mem::size_of::<GuestMethodInfo>(), 264);
        assert_eq!(std::mem::align_of::<GuestMethodInfo>(), 8);
        assert_eq!(GuestMethodInfo::default().imp, 0);
    }
}
