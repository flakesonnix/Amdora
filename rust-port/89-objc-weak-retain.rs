//! Slice 89 — `objc_retain`/`release` family, `objc_storeStrong`, the weak
//! family (`initWeak`/`storeWeak`/`loadWeak`/`destroyWeak`/`copyWeak`/
//! `moveWeak`) and the `objc_setProperty`/`objc_getProperty` family,
//! intercepted in `host_call_dispatch` for guest-like objects.
//!
//! C sources ported:
//! - `src/hostcall.c:1913-1934` — `objc_setProperty`/`objc_getProperty`
//!   block: prefix match on the stripped name, receiver gate, plain
//!   8-byte store/load at a register-supplied ivar offset.
//! - `src/hostcall.c:1936-1982` — retain/release/`objc_storeStrong`/weak
//!   block: leak-model retain/release, plain-slot `storeStrong` and weak
//!   operations, all gated on `guest_obj_like`.
//! - `src/hostcall.c:742-746` — `guest_safe_rd64`: `sigsetjmp`-guarded
//!   8-byte read (`g_fault_jb`/`g_fault_armed`, `tl.h:40-41`).
//! - `src/hostcall.c:747-763` — `guest_obj_like`: minimum-address and
//!   host-zone gates, isa sanity, guest-class-struct exclusion.
//! - `src/hostcall.c:384-390` — `guest_read_objc_str`, only as used by
//!   `guest_obj_like`'s class exclusion (64-byte buffer there).
//! - `src/hostcall.c:550-551,553-556` — mirror table declaration and
//!   `tl_guest_klass_of_class`, used by the set/getProperty receiver gate.
//! - `src/hostcall.c:234,239,291` — `p_object_getClass_fn` type, storage
//!   and its `dlsym` binding in `objc_rt_init` (binding not ported; see
//!   TODOs).
//! - `src/memory.c:11-21` — TLS fault jump buffer/armed flag/`fault_handler`
//!   (mirrored locally, as in slice 20; see TODOs).
//! - `src/memory.c:125-145,153-163,181` — `in_regions`, `rd_mem`,
//!   `strip_pac_impl`, referenced through the `extern "C"` block only.
//! - `src/tl.h:38,53-58,61` — `g_trace_imports`, the memory-helper
//!   declarations, `strip_pac`, and the `Cpu` layout.
//!
//! C semantics preserved (do not "fix" these while integrating):
//! - Leak model: a guest-like retain/autorelease-family call returns its
//!   argument unchanged and a release returns 0; the object is never
//!   freed and no refcount is touched. `objc_storeStrong` and the weak
//!   stores are plain 8-byte slot writes with no side table and no
//!   release of the old value. Weak load/copy only fire when the stored
//!   word is currently guest-like; otherwise they fall through to the
//!   generic host dispatch exactly as in C.
//! - `guest_obj_like` gates: `v < 0x1_0000_0000` is never object-like;
//!   the word must be in guest regions *or* in the host malloc/objc heap
//!   zone `[0x6000_0000_0000, 0x8000_0000_0000)` (this is what excludes
//!   FP bit patterns sitting in GP slots); `isa` must read safely, be
//!   non-zero and be in-regions; a readable class `ro` at `v+32` whose
//!   name at `ro+24` reads as a printable string excludes the candidate
//!   (guest class structs are not instances).
//! - `guest_safe_rd64` leaves `g_fault_armed` *set* on a fault (C
//!   returns from the `sigsetjmp` branch without disarming); it is only
//!   cleared by a later successful safe read. Preserved verbatim.
//! - Plain slot/receiver loads and stores (`setProperty`, `getProperty`,
//!   `storeStrong`, weak writes) are *unchecked* dereferences in C — no
//!   `sigsetjmp` guard and no `in_regions` check beyond the gates shown.
//!   A fault there reaches `fault_handler` disarmed and `_exit`s. This
//!   port keeps the unchecked `read_unaligned`/`write_unaligned` (C
//!   `memcpy` tolerates misaligned guest offsets) rather than adding
//!   guards that would change recoverable-vs-fatal behaviour.
//! - Property offsets come straight from registers: `getProperty` uses
//!   `x[2]`, exact-name `objc_setProperty` (`pn == "objc_setProperty"`
//!   after stripping one leading `_`) uses `x[5]`, every other
//!   setProperty-*prefixed* variant uses `x[3]`; the stored value is
//!   always `x[2]`, verbatim — including guest block pointers (C comment
//!   at `hostcall.c:1930`: copy semantics under the leak model keep the
//!   pointer, no `_Block_copy`). Offset overflow (`self+off < self`)
//!   suppresses the load (result 0) or store, but the call is still
//!   handled and returns.
//! - Name matching mirrors C's string handling: one leading `_` is
//!   stripped for the property prefix test and for the weak names under
//!   `wn`, while retain/release accept either the raw or once-stripped
//!   spelling and `objc_storeStrong` accepts exactly the two literals
//!   `"objc_storeStrong"`/`"_objc_storeStrong"`. The property test is a
//!   16-byte prefix (`strncmp`), so suffixed variants match.
//! - The `release-small` trace (`hostcall.c:1942-1944`) fires before the
//!   guest-like check, only under `g_trace_imports`, and never handles
//!   the call by itself.
//! - Evaluation order/short-circuiting is preserved where it is
//!   observable through the environment (receiver gate order in
//!   set/getProperty; `safe_rd64` before `guest_obj_like` in weak and
//!   storeStrong paths; moveWeak zeroes its source after writing its
//!   destination).
//!
//! Integration TODOs:
//! - Merge the locally defined `Cpu` and the `extern "C"` block with the
//!   shared definitions of the other slices (slices 01/09/20/54 define
//!   `Cpu`, `in_regions`, `strip_pac` and the fault TLS already); keep
//!   exactly one copy of each.
//! - Fault TLS: this slice mirrors `memory.c:11-13` locally (slice 20
//!   pattern) because `guest_safe_rd64` must be self-contained. At
//!   integration either install `objc_weak_retain_fault_handler` in
//!   place of the C `fault_handler` and point the rd_mem/wr_mem guards
//!   at these locals, or rewire `guest_safe_rd64` to the C
//!   `g_fault_jb`/`g_fault_armed` — do not run both handlers. Note the
//!   preserved armed-on-fault quirk above when auditing the chosen one.
//! - `p_object_getClass_fn` storage here is a local atomic slot; the
//!   `objc_rt_init` port must populate it from the same `dlsym` (or the
//!   C pointer must be exported) so the set/getProperty receiver gate's
//!   third clause sees the host `object_getClass`. Likewise the local
//!   mirror table must be unified with the mirror-class slice's table
//!   (`tl_mirrors`/`tl_nmirrors` at `hostcall.c:550-551`): exactly one
//!   table may answer `tl_guest_klass_of_class`.
//! - Call `try_handle_objc_property_retain_weak_current` from
//!   `host_call_dispatch` at the C position (`hostcall.c:1913`, after
//!   the preceding intercepts and before the `objc_alloc` block at
//!   `:1983`): `true` maps to C's `return` with `pc` already set to
//!   `strip_pac(x30)`, `false` falls through to the rest of dispatch.
//!   The name is passed exactly as C's `name` pointer (import spelling,
//!   with or without one leading `_`); the port assumes no interior NUL,
//!   as every C `strcmp`/`strncmp` caller does.
//! - `g_trace_imports` stays C-owned (`memory.c:5`); the extern decl
//!   below reads it for the release-small trace.

use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;
use std::os::raw::c_int;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

// ---------------------------------------------------------------------------
// Locally defined shared types (see TODOs: merge with slices 01/09/20/54)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61` field-for-field (`x[31]`, `sp`, `pc`, flags
/// `N,Z,C,V`, `v[32][2]`; `V` is renamed `v_overflow`, `v` is `simd`).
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
}

// ---------------------------------------------------------------------------
// Constants from the C blocks
// ---------------------------------------------------------------------------

/// `hostcall.c:748` — smallest address `guest_obj_like` will consider.
pub const GUEST_OBJ_MIN: u64 = 0x1_0000_0000;
/// `hostcall.c:749` — host malloc/objc heap zone admitted by
/// `guest_obj_like` even when not in guest regions.
pub const HOST_ZONE_LO: u64 = 0x6000_0000_0000;
pub const HOST_ZONE_HI: u64 = 0x8000_0000_0000; // exclusive
/// `hostcall.c:755` — `class_ro` sits at object offset 32 in guest layout.
pub const CLASS_RO_OFFSET: u64 = 32;
/// `hostcall.c:757` — class name pointer at `ro + 24`.
pub const CLASS_RO_NAME_OFFSET: u64 = 24;
/// `hostcall.c:758` — `char nm[64]` in `guest_obj_like`.
pub const CLASS_NAME_BUF_SIZE: usize = 64;
/// Property prefixes compared with `strncmp(..., 16)` at `hostcall.c:1915`.
pub const SET_PROPERTY_PREFIX: &str = "objc_setProperty";
pub const GET_PROPERTY_PREFIX: &str = "objc_getProperty";
/// `hostcall.c:1937` — retain/autorelease family spellings.
pub const RETAIN_NAMES: [&str; 6] = [
    "objc_retain",
    "objc_autorelease",
    "objc_claimAutoreleasedReturnValue",
    "objc_retainAutoreleaseReturnValue",
    "objc_retainAutoreleasedReturnValue",
    "objc_autoreleaseReturnValue",
];
/// `hostcall.c:1938` — release spellings.
pub const RELEASE_NAMES: [&str; 1] = ["objc_release"];
/// `hostcall.c:551` — `TlMirrorEnt tl_mirrors[1024]`.
pub const MAX_MIRRORS: usize = 1024;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// Opaque `sigjmp_buf` storage, over-allocated for Darwin arm64 exactly
/// as in slice 20 (its `SigJmpBuf`): the real buffer is 196 bytes.
#[repr(C, align(8))]
#[allow(dead_code)] // storage only ever handed to sigsetjmp/siglongjmp
pub struct SigJmpBuf {
    words: [u64; 32],
}

impl SigJmpBuf {
    const fn zeroed() -> Self {
        SigJmpBuf { words: [0; 32] }
    }
}

/// Darwin `struct __siginfo` prefix: `si_addr` at byte offset 24.
#[repr(C)]
pub struct SigInfo {
    pub si_signo: c_int,
    pub si_errno: c_int,
    pub si_code: c_int,
    pub si_pid: c_int,
    pub si_uid: u32,
    pub si_status: c_int,
    pub si_addr: *mut c_void,
}

extern "C" {
    fn sigsetjmp(env: *mut SigJmpBuf, savemask: c_int) -> c_int;
    fn siglongjmp(env: *mut SigJmpBuf, val: c_int) -> !;
    fn _exit(status: c_int) -> !;
    /// `memory.c:125` — is `[addr, addr+size)` inside one guest region?
    fn in_regions(addr: u64, size: u64) -> bool;
    /// `memory.c:153` — guarded guest read of `size` (1, 2, 4 or 8) bytes.
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `memory.c:181` — 48-bit strip when the masked value is in regions.
    fn strip_pac_impl(addr: u64) -> u64;
    /// `memory.c:5` (`tl.h:38`): gates the release-small trace.
    pub static mut g_trace_imports: bool;
}

thread_local! {
    /// Mirrors `_Thread_local sigjmp_buf g_fault_jb` (`memory.c:11`).
    static FAULT_JB: UnsafeCell<SigJmpBuf> = UnsafeCell::new(SigJmpBuf::zeroed());
    /// Mirrors `_Thread_local volatile sig_atomic_t g_fault_armed`
    /// (`memory.c:11`).
    static FAULT_ARMED: crate::glue::VolCell<bool> = crate::glue::VolCell::new(false);
    /// Mirrors `_Thread_local uint64_t g_fault_addr` (`memory.c:13`).
    static FAULT_ADDR: crate::glue::VolCell<u64> = crate::glue::VolCell::new(0);
}

fn fault_jb() -> *mut SigJmpBuf {
    FAULT_JB.with(|b| b.get())
}

/// Signal handler mirroring `fault_handler` (`memory.c:15-21`): if a
/// `guest_safe_rd64` copy is armed, record `si_addr` and `siglongjmp`
/// back to it; otherwise `_exit(128 + sig)`. See the fault-TLS TODO.
pub extern "C" fn objc_weak_retain_fault_handler(
    sig: c_int,
    info: *const SigInfo,
    _ctx: *mut c_void,
) {
    if FAULT_ARMED.with(|f| f.get()) {
        let addr = if info.is_null() {
            0
        } else {
            // SAFETY: `info` is the siginfo supplied by the kernel /
            // sigaction machinery for this signal.
            unsafe { (*info).si_addr as u64 }
        };
        FAULT_ADDR.with(|a| a.set(addr));
        let jb = fault_jb();
        // SAFETY: `jb` was established by `sigsetjmp` in
        // `guest_safe_rd64` on this thread and the armed flag says we
        // are inside that copy.
        unsafe { siglongjmp(jb, sig) }
    }
    // SAFETY: `_exit` never returns.
    unsafe { _exit(128 + sig) }
}

// ---------------------------------------------------------------------------
// `guest_safe_rd64` (`hostcall.c:742-746`)
// ---------------------------------------------------------------------------

/// Guarded 8-byte read: on success stores the word in `*out` and returns
/// `true`; on fault returns `false` leaving `*out` untouched — and, as
/// in C, leaves the armed flag set (see the header notes).
pub fn guest_safe_rd64(addr: u64, out: &mut u64) -> bool {
    let jb = fault_jb();
    // SAFETY: `jb` is this thread's mirrored jump buffer; `sigsetjmp`
    // returns 0 here or via `siglongjmp` from the fault handler. `addr`
    // and `out` are not modified between this call and the copy, so
    // their values survive a longjmp back, as POSIX requires.
    let jumped = unsafe { sigsetjmp(jb, 1) };
    if jumped != 0 {
        return false; // C does not disarm on this branch: preserved.
    }
    FAULT_ARMED.with(|f| f.set(true));
    // SAFETY: an 8-byte `memcpy` from the raw guest address, exactly as
    // in C; unaligned guest offsets are tolerated by the read.
    let v = unsafe { ptr::read_unaligned(addr as *const u64) };
    *out = v;
    FAULT_ARMED.with(|f| f.set(false));
    true
}

// ---------------------------------------------------------------------------
// Host `object_getClass` pointer + mirror table
// (`hostcall.c:234,239,550-551,553-556`)
// ---------------------------------------------------------------------------

/// C `tl_objclass_fn`: `void *(*)(void *)`.
pub type ObjClassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

/// Local stand-in for the C `static tl_objclass_fn p_object_getClass_fn`
/// (`hostcall.c:239`), populated by the `objc_rt_init` port at
/// integration (see TODOs). Stored as a raw pointer so the slot itself
/// needs no `unsafe` to touch.
static OBJECT_GET_CLASS_FN: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

/// Installs (or clears, with `None`) the host `object_getClass` pointer
/// the receiver gate calls. Integration seam for `objc_rt_init`'s
/// `dlsym(lo, "object_getClass")` (`hostcall.c:291`).
pub fn set_object_get_class_fn(f: Option<ObjClassFn>) {
    let p = match f {
        Some(f) => f as usize as *mut c_void,
        None => ptr::null_mut(),
    };
    OBJECT_GET_CLASS_FN.store(p, Ordering::Relaxed);
}

/// The currently installed `object_getClass` pointer, if any.
pub fn object_get_class_fn() -> Option<ObjClassFn> {
    let p = OBJECT_GET_CLASS_FN.load(Ordering::Relaxed);
    if p.is_null() {
        None
    } else {
        // SAFETY: function pointers and data pointers have the same
        // size on the supported (Darwin arm64) target, and `p` was
        // stored from an `ObjClassFn` by `set_object_get_class_fn`.
        Some(unsafe { std::mem::transmute::<*mut c_void, ObjClassFn>(p) })
    }
}

/// Mirrors `TlMirrorEnt` (`hostcall.c:550`): one host mirror class and
/// the guest class it mirrors.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TlMirrorEnt {
    pub gklass: u64,
    pub mclass: *mut c_void,
}

impl TlMirrorEnt {
    const EMPTY: Self = Self {
        gklass: 0,
        mclass: ptr::null_mut(),
    };
}

/// Local stand-in for `static TlMirrorEnt tl_mirrors[1024]`
/// (`hostcall.c:551`); must be unified with the mirror-class slice's
/// table at integration (see TODOs).
static mut TL_MIRRORS: [TlMirrorEnt; MAX_MIRRORS] = [TlMirrorEnt::EMPTY; MAX_MIRRORS];
/// Local stand-in for `static int tl_nmirrors` (`hostcall.c:551`).
static TL_NMIRRORS: AtomicUsize = AtomicUsize::new(0);

/// Port of `tl_guest_klass_of_class` (`hostcall.c:553-556`): the guest
/// class behind a host mirror class pointer, or 0 when `cls` is not a
/// known mirror.
pub fn tl_guest_klass_of_class(cls: *mut c_void) -> u64 {
    let n = TL_NMIRRORS.load(Ordering::Relaxed).min(MAX_MIRRORS);
    for i in 0..n {
        // SAFETY: `i < n <= MAX_MIRRORS`, so the offset is inside the
        // static table; mirror creation (the C writer) is external to
        // this slice — see TODOs.
        let ent = unsafe {
            ptr::addr_of!(TL_MIRRORS)
                .cast::<TlMirrorEnt>()
                .add(i)
                .read()
        };
        if ent.mclass as usize == cls as usize {
            return ent.gklass;
        }
    }
    0
}

// ---------------------------------------------------------------------------
// Environment abstraction over the C memory/objc helpers
// ---------------------------------------------------------------------------

/// The C facilities the ported blocks consult. The production
/// implementation ([`CGuestObjEnv`]) forwards to the `extern "C"`
/// helpers above; tests substitute a fake memory map so the *logic* of
/// `guest_obj_like` and the dispatch blocks can be exercised without
/// guest regions or a signal handler.
pub trait GuestObjEnv {
    /// C `in_regions(addr, size)` (`memory.c:125`).
    fn in_regions(&self, addr: u64, size: u64) -> bool;
    /// C `guest_safe_rd64(addr, &v)` (`hostcall.c:742`): `Some(word)` on
    /// a successful guarded read, `None` on fault.
    fn safe_rd64(&self, addr: u64) -> Option<u64>;
    /// C `rd_mem(addr, size)` (`memory.c:153`), the unguarded-except-
    /// exit-on-fault read used by `guest_read_objc_str`.
    fn rd_mem(&self, addr: u64, size: u32) -> u64;
    /// C `strip_pac(addr)` (`tl.h:58`): the return-address adjustment
    /// applied to `x30` on every handled call.
    fn strip_pac(&self, addr: u64) -> u64;
    /// The third receiver-gate clause of `hostcall.c:1918`:
    /// `p_object_getClass_fn && tl_guest_klass_of_class(p_object_getClass_fn(self))`
    /// evaluated as a whole, i.e. 0 without calling anything when no
    /// host `object_getClass` is installed.
    fn guest_klass_of_self(&self, self_addr: u64) -> u64;
    /// C `g_trace_imports` (`tl.h:38`).
    fn trace_imports(&self) -> bool;
}

/// Production environment backed by the C helpers in `memory.c` and the
/// locally mirrored fault state.
pub struct CGuestObjEnv;

impl GuestObjEnv for CGuestObjEnv {
    fn in_regions(&self, addr: u64, size: u64) -> bool {
        // SAFETY: plain integers in, registry lookup out, as in C.
        unsafe { in_regions(addr, size) }
    }

    fn safe_rd64(&self, addr: u64) -> Option<u64> {
        let mut v = 0u64;
        if guest_safe_rd64(addr, &mut v) {
            Some(v)
        } else {
            None
        }
    }

    fn rd_mem(&self, addr: u64, size: u32) -> u64 {
        // SAFETY: `rd_mem` is the C guarded read (`memory.c:153`); it
        // exits 139 on a fault outside guest regions, as in C.
        unsafe { rd_mem(addr, size as c_int) }
    }

    fn strip_pac(&self, addr: u64) -> u64 {
        // SAFETY: forwards to `strip_pac_impl` (`memory.c:181`).
        unsafe { strip_pac_impl(addr) }
    }

    fn guest_klass_of_self(&self, self_addr: u64) -> u64 {
        match object_get_class_fn() {
            // C checks the function pointer before calling it.
            None => 0,
            Some(f) => {
                // SAFETY: `f` is the host `object_getClass`
                // (`void *(*)(void *)`); the argument is the raw guest
                // receiver address, handed over exactly as C does.
                let cls = unsafe { f(self_addr as *mut c_void) };
                tl_guest_klass_of_class(cls)
            }
        }
    }

    fn trace_imports(&self) -> bool {
        // SAFETY: plain C `_Bool` read; a stale value could only add or
        // drop a diagnostic line.
        unsafe { ptr::addr_of!(g_trace_imports).read() }
    }
}

// ---------------------------------------------------------------------------
// `guest_read_objc_str` (`hostcall.c:384-390`) and `guest_obj_like`
// (`hostcall.c:747-763`)
// ---------------------------------------------------------------------------

/// Port of `guest_read_objc_str`: copies a printable-ASCII guest string
/// into `buf` (NUL-terminated, at most `buf.len() - 1` chars) and
/// returns whether at least one char was read. As in C, a string that
/// fills the buffer has its last byte overwritten with NUL, and a
/// non-printable first byte fails leaving `buf` untouched.
///
/// Deviation (defensive, unreachable from `guest_obj_like`): an empty
/// `buf` returns `false` instead of C's out-of-bounds `buf[bufsz-1]`.
pub fn guest_read_objc_str_with<E: GuestObjEnv>(env: &E, ptr: u64, buf: &mut [u8]) -> bool {
    if ptr == 0 || !env.in_regions(ptr, 1) {
        return false;
    }
    if buf.is_empty() {
        return false;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let c = env.rd_mem(ptr.wrapping_add(i as u64), 1) as u8;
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

/// Port of `guest_obj_like` (`hostcall.c:747-763`) over an explicit
/// environment; see the header notes for the preserved gates.
pub fn guest_obj_like_with<E: GuestObjEnv>(env: &E, v: u64) -> bool {
    if v < GUEST_OBJ_MIN {
        return false;
    }
    if !env.in_regions(v, 8) && !(HOST_ZONE_LO..HOST_ZONE_HI).contains(&v) {
        return false;
    }
    let Some(isa) = env.safe_rd64(v) else {
        return false;
    };
    if isa == 0 || !env.in_regions(isa, 1) {
        return false;
    }
    // Exclude guest class structs themselves: a readable `ro` at v+32
    // (in-regions, 32 bytes) with a printable name at ro+24 means `v`
    // is a class, not an instance. C keeps `ro = 0` when the read
    // faults, which simply skips the exclusion.
    let ro = env.safe_rd64(v.wrapping_add(CLASS_RO_OFFSET)).unwrap_or(0);
    if ro != 0 && env.in_regions(ro, 32) {
        if let Some(np) = env.safe_rd64(ro.wrapping_add(CLASS_RO_NAME_OFFSET)) {
            if np != 0 && env.in_regions(np, 1) {
                let mut nm = [0u8; CLASS_NAME_BUF_SIZE];
                if guest_read_objc_str_with(env, np, &mut nm) {
                    return false;
                }
            }
        }
    }
    true
}

/// `guest_obj_like` against the production C environment.
pub fn guest_obj_like(v: u64) -> bool {
    guest_obj_like_with(&CGuestObjEnv, v)
}

// ---------------------------------------------------------------------------
// Name classification (`hostcall.c:1914-1915,1927,1937-1941,1949-1954`)
// ---------------------------------------------------------------------------

/// C `name + (name[0] == '_' ? 1 : 0)`: strips at most one leading `_`.
pub fn strip_one_leading_underscore(name: &str) -> &str {
    name.strip_prefix('_').unwrap_or(name)
}

/// Which property entry point a (possibly `_`-prefixed) import name
/// denotes under the 16-byte prefix test at `hostcall.c:1915`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropertyKind {
    /// `objc_getProperty` prefix: offset from `x[2]`.
    Get,
    /// Exactly `objc_setProperty` (`pn`): offset from `x[5]`.
    SetExact,
    /// Any other `objc_setProperty`-prefixed variant: offset from `x[3]`.
    SetOther,
}

/// Classifies property names exactly as `hostcall.c:1914-1915,1927`:
/// the prefix test runs on the once-stripped name, and the exact-name
/// test for the `x[5]` offset also runs on the stripped name.
pub fn property_kind(name: &str) -> Option<PropertyKind> {
    let pn = strip_one_leading_underscore(name);
    if pn.starts_with(GET_PROPERTY_PREFIX) {
        Some(PropertyKind::Get)
    } else if pn.starts_with(SET_PROPERTY_PREFIX) {
        if pn == SET_PROPERTY_PREFIX {
            Some(PropertyKind::SetExact)
        } else {
            Some(PropertyKind::SetOther)
        }
    } else {
        None
    }
}

/// Retain/autorelease family test (`hostcall.c:1940`: raw spelling or
/// once-stripped spelling in `RETAIN_NAMES`; the stripped test alone is
/// equivalent because a name with no leading `_` strips to itself).
pub fn is_retain_name(name: &str) -> bool {
    RETAIN_NAMES.contains(&strip_one_leading_underscore(name))
}

/// Release test (`hostcall.c:1941`), same spelling rule as retain.
pub fn is_release_name(name: &str) -> bool {
    RELEASE_NAMES.contains(&strip_one_leading_underscore(name))
}

/// `objc_storeStrong` test (`hostcall.c:1949`): exactly the two
/// literals C compares against, no generic stripping.
pub fn is_store_strong_name(name: &str) -> bool {
    name == "objc_storeStrong" || name == "_objc_storeStrong"
}

// ---------------------------------------------------------------------------
// Unchecked plain accesses and the handled-return tail
// ---------------------------------------------------------------------------

/// Plain 8-byte load, C `memcpy(&v, (void*)addr, 8)` at
/// `hostcall.c:1924` / `*(uint64_t*)addr` elsewhere. Module-private: the
/// dispatch call sites establish the same preconditions C checks before
/// dereferencing (non-zero slot, guest-like contents, non-wrapping
/// offset); a fault here is the C disarmed-fault `_exit`, not a
/// recoverable `None`.
fn read_u64_plain(addr: u64) -> u64 {
    // SAFETY: precondition established by the caller (see above), as in C.
    unsafe { ptr::read_unaligned(addr as *const u64) }
}

/// Plain 8-byte store; see [`read_u64_plain`] for the contract.
fn write_u64_plain(addr: u64, v: u64) {
    // SAFETY: precondition established by the caller (see above), as in C.
    unsafe { ptr::write_unaligned(addr as *mut u64, v) };
}

/// The handled-call tail used throughout C: `cpu.x[0] = ret;`
/// `cpu.pc = strip_pac(cpu.x[30]); return`.
fn finish<E: GuestObjEnv>(cpu: &mut Cpu, ret: u64, env: &E) {
    cpu.x[0] = ret;
    cpu.pc = env.strip_pac(cpu.x[30]);
}

/// C `%#llx` rendering for the release-small trace: `0x…` lowercase,
/// plain `0` for zero (the `#` flag only prefixes non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

// ---------------------------------------------------------------------------
// `objc_setProperty` / `objc_getProperty` block (`hostcall.c:1913-1934`)
// ---------------------------------------------------------------------------

/// Handles the property family for an explicit environment. Returns
/// `true` when the call was handled (registers/`pc` updated as in C),
/// `false` to fall through to the rest of `host_call_dispatch`.
pub fn try_handle_objc_property_with<E: GuestObjEnv>(
    cpu: &mut Cpu,
    name: &str,
    env: &E,
) -> bool {
    let Some(kind) = property_kind(name) else {
        return false;
    };
    let receiver = cpu.x[0];
    // `hostcall.c:1918`, short-circuit order preserved: guest-like,
    // then in guest regions, then a host mirror class with a known
    // guest class behind it.
    let recv_ok = receiver != 0
        && (guest_obj_like_with(env, receiver)
            || env.in_regions(receiver, 8)
            || env.guest_klass_of_self(receiver) != 0);
    if !recv_ok {
        return false;
    }
    match kind {
        PropertyKind::Get => {
            let off = cpu.x[2];
            let addr = receiver.wrapping_add(off);
            let mut v = 0u64;
            if addr >= receiver {
                // SAFETY: receiver gate passed and the offset did not
                // wrap, exactly C's `self+off>=self` memcpy precondition.
                v = read_u64_plain(addr);
            }
            finish(cpu, v, env);
            true
        }
        PropertyKind::SetExact | PropertyKind::SetOther => {
            let off = if kind == PropertyKind::SetExact {
                cpu.x[5]
            } else {
                cpu.x[3]
            };
            let val = cpu.x[2];
            let addr = receiver.wrapping_add(off);
            if addr >= receiver {
                // SAFETY: as the get path; the value is stored verbatim
                // (guest blocks included — leak model, `hostcall.c:1930`).
                write_u64_plain(addr, val);
            }
            finish(cpu, 0, env);
            true
        }
    }
}

/// [`try_handle_objc_property_with`] against the production C
/// environment.
pub fn try_handle_objc_property_current(cpu: &mut Cpu, name: &str) -> bool {
    try_handle_objc_property_with(cpu, name, &CGuestObjEnv)
}

// ---------------------------------------------------------------------------
// Retain/release/storeStrong/weak block (`hostcall.c:1936-1982`)
// ---------------------------------------------------------------------------

/// Handles the retain/release family, `objc_storeStrong` and the weak
/// family for an explicit environment, in C's check order. Returns
/// `true` when handled, `false` to fall through to generic dispatch.
pub fn try_handle_objc_retain_weak_with<E: GuestObjEnv>(
    cpu: &mut Cpu,
    name: &str,
    env: &E,
) -> bool {
    let is_retain = is_retain_name(name);
    let is_release = is_release_name(name);

    // `hostcall.c:1942-1944`: diagnostic only, never handles the call.
    if env.trace_imports() && is_release && cpu.x[0] != 0 && cpu.x[0] < GUEST_OBJ_MIN {
        let mut m80 = 0u64;
        if cpu.x[20] != 0 && cpu.x[20] >= GUEST_OBJ_MIN {
            if let Some(v) = env.safe_rd64(cpu.x[20].wrapping_add(80)) {
                m80 = v;
            }
        }
        eprint!(
            "tl-run: release-small x0={} lr={} x19={} x20={} mem[x20+80]={}\n",
            c_hex(cpu.x[0]),
            c_hex(cpu.x[30]),
            c_hex(cpu.x[19]),
            c_hex(cpu.x[20]),
            c_hex(m80),
        );
    }

    if (is_retain || is_release) && guest_obj_like_with(env, cpu.x[0]) {
        let ret = if is_retain { cpu.x[0] } else { 0 };
        finish(cpu, ret, env);
        return true;
    }

    if is_store_strong_name(name) {
        let slot = cpu.x[0];
        let val = cpu.x[1];
        // `hostcall.c:1951`, short-circuit order preserved: new value
        // first, then (non-null slot only) the old slot contents.
        let mut guest_like = guest_obj_like_with(env, val);
        if !guest_like && slot != 0 {
            if let Some(old) = env.safe_rd64(slot) {
                guest_like = guest_obj_like_with(env, old);
            }
        }
        if guest_like && slot != 0 {
            // SAFETY: C stores plainly once `gl && slot`; the old value
            // is discarded without release (leak model).
            write_u64_plain(slot, val);
            finish(cpu, val, env);
            return true;
        }
    }

    let wn = strip_one_leading_underscore(name);

    if wn == "objc_initWeak" || wn == "objc_storeWeak" {
        if cpu.x[0] != 0 && guest_obj_like_with(env, cpu.x[1]) {
            // SAFETY: C's precondition is exactly this gate: non-null
            // destination slot and a guest-like value.
            write_u64_plain(cpu.x[0], cpu.x[1]);
            let v = cpu.x[1];
            finish(cpu, v, env);
            return true;
        }
    }

    if wn == "objc_loadWeak" || wn == "objc_loadWeakRetained" {
        if cpu.x[0] != 0 {
            if let Some(v) = env.safe_rd64(cpu.x[0]) {
                if guest_obj_like_with(env, v) {
                    finish(cpu, v, env);
                    return true;
                }
            }
        }
    }

    if wn == "objc_destroyWeak" {
        if cpu.x[0] != 0 {
            if let Some(v) = env.safe_rd64(cpu.x[0]) {
                if guest_obj_like_with(env, v) {
                    // SAFETY: same gate shape as loadWeak; C zeroes the
                    // slot and returns the slot address unchanged.
                    write_u64_plain(cpu.x[0], 0);
                    let slot = cpu.x[0];
                    finish(cpu, slot, env);
                    return true;
                }
            }
        }
    }

    if wn == "objc_copyWeak" || wn == "objc_moveWeak" {
        if cpu.x[1] != 0 {
            if let Some(v) = env.safe_rd64(cpu.x[1]) {
                if guest_obj_like_with(env, v) {
                    if cpu.x[0] != 0 {
                        // SAFETY: gated on a successful safe read of a
                        // guest-like source, as in C.
                        write_u64_plain(cpu.x[0], v);
                    }
                    if wn == "objc_moveWeak" && cpu.x[1] != 0 {
                        write_u64_plain(cpu.x[1], 0);
                    }
                    finish(cpu, v, env);
                    return true;
                }
            }
        }
    }

    false
}

/// [`try_handle_objc_retain_weak_with`] against the production C
/// environment.
pub fn try_handle_objc_retain_weak_current(cpu: &mut Cpu, name: &str) -> bool {
    try_handle_objc_retain_weak_with(cpu, name, &CGuestObjEnv)
}

/// Both C blocks in their `host_call_dispatch` order (property first,
/// then retain/release/storeStrong/weak).
pub fn try_handle_objc_property_retain_weak_with<E: GuestObjEnv>(
    cpu: &mut Cpu,
    name: &str,
    env: &E,
) -> bool {
    if try_handle_objc_property_with(cpu, name, env) {
        return true;
    }
    try_handle_objc_retain_weak_with(cpu, name, env)
}

/// [`try_handle_objc_property_retain_weak_with`] against the production
/// C environment; the integration entry point (see TODOs).
pub fn try_handle_objc_property_retain_weak_current(cpu: &mut Cpu, name: &str) -> bool {
    try_handle_objc_property_retain_weak_with(cpu, name, &CGuestObjEnv)
}

// ---------------------------------------------------------------------------
// Tests: dispatch logic over a fake byte-map environment. Plain stores
// still land in real test buffers (the addresses in cpu.x), while every
// classification read (`guest_obj_like`, weak loads) is served from the
// fake map, mirroring what the same addresses would contain in guest
// memory. The production `guest_safe_rd64` is exercised only on a valid
// address: faulting it needs the C signal handler installed.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};

    const LR: u64 = 0x1_0000_9000;
    const FAKE_ISA: u64 = 0x1_0000_1000;
    const FAKE_RO: u64 = 0x1_0000_2000;
    const FAKE_NAME: u64 = 0x1_0000_3000;
    /// A guest-like object address inside the host zone, so it passes
    /// `guest_obj_like` without needing an `in_regions` entry.
    const OBJ: u64 = 0x6000_0000_1000;
    const OLD_OBJ: u64 = 0x6000_0000_2000;
    const NOT_OBJ: u64 = 0x6000_0000_3000;

    struct FakeEnv {
        regions: RefCell<Vec<(u64, u64)>>,
        bytes: RefCell<HashMap<u64, u8>>,
        faults: RefCell<HashSet<u64>>,
        guest_klass: RefCell<HashMap<u64, u64>>,
        guest_klass_calls: RefCell<Vec<u64>>,
        trace: bool,
    }

    impl FakeEnv {
        fn new(trace: bool) -> Self {
            let env = Self {
                regions: RefCell::new(Vec::new()),
                bytes: RefCell::new(HashMap::new()),
                faults: RefCell::new(HashSet::new()),
                guest_klass: RefCell::new(HashMap::new()),
                guest_klass_calls: RefCell::new(Vec::new()),
                trace,
            };
            env.add_region(FAKE_ISA, FAKE_ISA + 8);
            env
        }

        fn add_region(&self, lo: u64, hi: u64) {
            self.regions.borrow_mut().push((lo, hi));
        }

        fn write_u64(&self, addr: u64, v: u64) {
            for i in 0..8u64 {
                self.bytes
                    .borrow_mut()
                    .insert(addr.wrapping_add(i), (v >> (8 * i)) as u8);
            }
        }

        fn write_bytes(&self, addr: u64, data: &[u8]) {
            for (i, &b) in data.iter().enumerate() {
                self.bytes
                    .borrow_mut()
                    .insert(addr.wrapping_add(i as u64), b);
            }
        }

        /// Registers `addr` as a guest-like instance: in-regions, valid
        /// isa, and a null `ro` at +32 so the class exclusion is skipped.
        fn make_object(&self, addr: u64) {
            self.add_region(addr, addr.wrapping_add(64));
            self.write_u64(addr, FAKE_ISA);
            self.write_u64(addr.wrapping_add(CLASS_RO_OFFSET), 0);
        }

        /// Registers `addr` as a guest *class*: readable ro whose name
        /// reads as a printable string, so `guest_obj_like` excludes it.
        fn make_class(&self, addr: u64) {
            self.make_object(addr);
            self.add_region(FAKE_RO, FAKE_RO + 32);
            self.write_u64(
                addr.wrapping_add(CLASS_RO_OFFSET),
                FAKE_RO,
            );
            self.write_u64(FAKE_RO + CLASS_RO_NAME_OFFSET, FAKE_NAME);
            self.add_region(FAKE_NAME, FAKE_NAME + 16);
            self.write_bytes(FAKE_NAME, b"FakeClass\0");
        }

        fn guest_cpu(x0: u64) -> Cpu {
            let mut cpu = Cpu::new();
            cpu.x[0] = x0;
            cpu.x[30] = LR;
            cpu.pc = 0xDEAD;
            cpu
        }
    }

    impl GuestObjEnv for FakeEnv {
        fn in_regions(&self, addr: u64, size: u64) -> bool {
            let end = addr.wrapping_add(size);
            end >= addr
                && self
                    .regions
                    .borrow()
                    .iter()
                    .any(|&(lo, hi)| lo <= addr && end <= hi)
        }

        fn safe_rd64(&self, addr: u64) -> Option<u64> {
            if self.faults.borrow().contains(&addr) {
                return None;
            }
            let mut v = 0u64;
            for i in 0..8u64 {
                let b = *self.bytes.borrow().get(&addr.wrapping_add(i))?;
                v |= (b as u64) << (8 * i);
            }
            Some(v)
        }

        fn rd_mem(&self, addr: u64, size: u32) -> u64 {
            let mut v = 0u64;
            for i in 0..size as u64 {
                if let Some(&b) = self.bytes.borrow().get(&addr.wrapping_add(i)) {
                    v |= (b as u64) << (8 * i);
                }
            }
            v
        }

        fn strip_pac(&self, addr: u64) -> u64 {
            addr // identity: tests observe `pc == LR` verbatim
        }

        fn guest_klass_of_self(&self, self_addr: u64) -> u64 {
            self.guest_klass_calls.borrow_mut().push(self_addr);
            self.guest_klass
                .borrow()
                .get(&self_addr)
                .copied()
                .unwrap_or(0)
        }

        fn trace_imports(&self) -> bool {
            self.trace
        }
    }

    #[test]
    fn name_classification_matches_c_spellings() {
        for n in RETAIN_NAMES {
            assert!(is_retain_name(n));
            assert!(is_retain_name(&format!("_{n}")));
            assert!(!is_release_name(n));
        }
        assert!(is_release_name("objc_release"));
        assert!(is_release_name("_objc_release"));
        assert!(!is_retain_name("__objc_retain"), "only one _ stripped");
        assert!(!is_retain_name("objc_retain_Count"));
        assert!(is_store_strong_name("objc_storeStrong"));
        assert!(is_store_strong_name("_objc_storeStrong"));
        assert!(!is_store_strong_name("__objc_storeStrong"));
        assert!(!is_store_strong_name("objc_storeStrongX"));

        assert_eq!(property_kind("objc_setProperty"), Some(PropertyKind::SetExact));
        assert_eq!(property_kind("_objc_setProperty"), Some(PropertyKind::SetExact));
        assert_eq!(
            property_kind("objc_setProperty_atomic"),
            Some(PropertyKind::SetOther)
        );
        assert_eq!(
            property_kind("_objc_setProperty_nonatomic_copy"),
            Some(PropertyKind::SetOther)
        );
        assert_eq!(property_kind("objc_getProperty"), Some(PropertyKind::Get));
        assert_eq!(property_kind("_objc_getPropertyRetained"), Some(PropertyKind::Get));
        assert_eq!(property_kind("objc_setPropert"), None, "15 chars: prefix needs 16");
        assert_eq!(property_kind("__objc_setProperty"), None);
        assert_eq!(property_kind("objc_retain"), None);
        assert_eq!(property_kind(""), None);
    }

    #[test]
    fn guest_obj_like_gates() {
        let env = FakeEnv::new(false);
        env.make_object(OBJ);
        assert!(guest_obj_like_with(&env, OBJ));

        // Below the minimum: never object-like, even fully registered.
        env.make_object(0x1000);
        assert!(!guest_obj_like_with(&env, 0x1000));

        // Outside regions and outside the host zone: rejected up front.
        assert!(!guest_obj_like_with(&env, 0x2_0000_0000));

        // Guest class structs are excluded by the readable ro name.
        env.make_class(OLD_OBJ);
        assert!(!guest_obj_like_with(&env, OLD_OBJ));

        // isa == 0: rejected.
        env.make_object(NOT_OBJ);
        env.write_u64(NOT_OBJ, 0);
        assert!(!guest_obj_like_with(&env, NOT_OBJ));

        // Faulting isa read: rejected.
        env.make_object(0x6000_0000_4000);
        env.faults.borrow_mut().insert(0x6000_0000_4000);
        assert!(!guest_obj_like_with(&env, 0x6000_0000_4000));

        // Faulting ro read: ro stays 0 in C, candidate stays object-like.
        env.make_object(0x6000_0000_5000);
        env.faults.borrow_mut().insert(0x6000_0000_5000 + 32);
        assert!(guest_obj_like_with(&env, 0x6000_0000_5000));

        // ro present but its name does not read as a string: object-like.
        env.make_object(0x6000_0000_6000);
        env.write_u64(0x6000_0000_6000 + 32, FAKE_RO);
        env.write_u64(FAKE_RO + 24, FAKE_NAME);
        env.add_region(FAKE_RO, FAKE_RO + 32);
        env.add_region(FAKE_NAME, FAKE_NAME + 16);
        env.write_bytes(FAKE_NAME, &[1, 2, 3, 0]);
        assert!(guest_obj_like_with(&env, 0x6000_0000_6000));
    }

    #[test]
    fn retain_returns_value_release_returns_zero() {
        let env = FakeEnv::new(false);
        env.make_object(OBJ);

        let mut cpu = FakeEnv::guest_cpu(OBJ);
        assert!(try_handle_objc_retain_weak_with(&mut cpu, "objc_retain", &env));
        assert_eq!(cpu.x[0], OBJ);
        assert_eq!(cpu.pc, LR);

        let mut cpu = FakeEnv::guest_cpu(OBJ);
        assert!(try_handle_objc_retain_weak_with(
            &mut cpu,
            "_objc_claimAutoreleasedReturnValue",
            &env
        ));
        assert_eq!(cpu.x[0], OBJ);
        assert_eq!(cpu.pc, LR);

        let mut cpu = FakeEnv::guest_cpu(OBJ);
        assert!(try_handle_objc_retain_weak_with(&mut cpu, "objc_release", &env));
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, LR);

        // Non-guest-like argument: fall through untouched.
        let mut cpu = FakeEnv::guest_cpu(NOT_OBJ);
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_retain", &env));
        assert_eq!((cpu.x[0], cpu.pc), (NOT_OBJ, 0xDEAD));

        // Double underscore never matches.
        let mut cpu = FakeEnv::guest_cpu(OBJ);
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "__objc_release", &env));
    }

    #[test]
    fn release_small_trace_path_falls_through() {
        // x0 small + trace on: prints the diagnostic, then falls through
        // (a small x0 can never be guest-like). Output itself is not
        // asserted; the observable contract is the fallthrough.
        let env = FakeEnv::new(true);
        env.make_object(OBJ);
        let mut cpu = FakeEnv::guest_cpu(0x123);
        cpu.x[19] = 0xAAA;
        cpu.x[20] = OBJ;
        env.write_u64(OBJ + 80, 0xABCD); // the mem[x20+80] the trace prints
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_release", &env));
        assert_eq!(cpu.x[0], 0x123);

        // Same with the trace off: identical fallthrough, no diagnostic.
        let env = FakeEnv::new(false);
        let mut cpu = FakeEnv::guest_cpu(0x123);
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_release", &env));
    }

    #[test]
    fn store_strong_plain_slot_store() {
        let env = FakeEnv::new(false);
        env.make_object(OBJ);
        env.make_object(OLD_OBJ);

        // New value guest-like: plain store, returns the new value.
        let mut slot = Box::new(0u64);
        let slot_addr = &mut *slot as *mut u64 as u64;
        let mut cpu = FakeEnv::guest_cpu(slot_addr);
        cpu.x[1] = OBJ;
        assert!(try_handle_objc_retain_weak_with(&mut cpu, "_objc_storeStrong", &env));
        assert_eq!(*slot, OBJ);
        assert_eq!((cpu.x[0], cpu.pc), (OBJ, LR));

        // New value not guest-like, old slot contents guest-like: stores.
        let mut slot = Box::new(0u64);
        let slot_addr = &mut *slot as *mut u64 as u64;
        env.write_u64(slot_addr, OLD_OBJ);
        let mut cpu = FakeEnv::guest_cpu(slot_addr);
        cpu.x[1] = NOT_OBJ;
        assert!(try_handle_objc_retain_weak_with(&mut cpu, "objc_storeStrong", &env));
        assert_eq!(*slot, NOT_OBJ);
        assert_eq!(cpu.x[0], NOT_OBJ);

        // Neither guest-like: fall through, slot untouched.
        let mut slot = Box::new(0x777u64);
        let slot_addr = &mut *slot as *mut u64 as u64;
        env.write_u64(slot_addr, NOT_OBJ);
        let mut cpu = FakeEnv::guest_cpu(slot_addr);
        cpu.x[1] = NOT_OBJ;
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_storeStrong", &env));
        assert_eq!(*slot, 0x777);
        assert_eq!(cpu.x[0], slot_addr);

        // Guest-like value but null slot: C's `gl && slot` falls through.
        let mut cpu = FakeEnv::guest_cpu(0);
        cpu.x[1] = OBJ;
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_storeStrong", &env));
        assert_eq!(cpu.x[0], 0);
    }

    #[test]
    fn init_and_store_weak_plain_slot() {
        let env = FakeEnv::new(false);
        env.make_object(OBJ);

        for name in ["objc_initWeak", "_objc_storeWeak"] {
            let mut slot = Box::new(0u64);
            let slot_addr = &mut *slot as *mut u64 as u64;
            let mut cpu = FakeEnv::guest_cpu(slot_addr);
            cpu.x[1] = OBJ;
            assert!(try_handle_objc_retain_weak_with(&mut cpu, name, &env), "{name}");
            assert_eq!(*slot, OBJ);
            assert_eq!((cpu.x[0], cpu.pc), (OBJ, LR));
        }

        // Non-guest-like value: fall through.
        let mut slot = Box::new(0x55u64);
        let slot_addr = &mut *slot as *mut u64 as u64;
        let mut cpu = FakeEnv::guest_cpu(slot_addr);
        cpu.x[1] = NOT_OBJ;
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_initWeak", &env));
        assert_eq!(*slot, 0x55);

        // Null destination: fall through even for a guest-like value.
        let mut cpu = FakeEnv::guest_cpu(0);
        cpu.x[1] = OBJ;
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_storeWeak", &env));
    }

    #[test]
    fn load_weak_requires_guest_like_contents() {
        let env = FakeEnv::new(false);
        env.make_object(OBJ);

        let mut slot = Box::new(OBJ);
        let slot_addr = &mut *slot as *mut u64 as u64;
        env.write_u64(slot_addr, OBJ);
        let mut cpu = FakeEnv::guest_cpu(slot_addr);
        assert!(try_handle_objc_retain_weak_with(&mut cpu, "objc_loadWeakRetained", &env));
        assert_eq!((cpu.x[0], cpu.pc), (OBJ, LR));

        // Contents not guest-like: fall through, x0 still the slot address.
        env.write_u64(slot_addr, NOT_OBJ);
        let mut cpu = FakeEnv::guest_cpu(slot_addr);
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_loadWeak", &env));
        assert_eq!(cpu.x[0], slot_addr);

        // Faulting slot read: fall through.
        env.faults.borrow_mut().insert(slot_addr);
        let mut cpu = FakeEnv::guest_cpu(slot_addr);
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_loadWeak", &env));
    }

    #[test]
    fn destroy_weak_zeroes_only_guest_like_slots() {
        let env = FakeEnv::new(false);
        env.make_object(OBJ);

        let mut slot = Box::new(OBJ);
        let slot_addr = &mut *slot as *mut u64 as u64;
        env.write_u64(slot_addr, OBJ);
        let mut cpu = FakeEnv::guest_cpu(slot_addr);
        assert!(try_handle_objc_retain_weak_with(&mut cpu, "_objc_destroyWeak", &env));
        assert_eq!(*slot, 0);
        assert_eq!((cpu.x[0], cpu.pc), (slot_addr, LR)); // C: cpu.x[0] = cpu.x[0]

        // Non-guest-like contents: fall through, slot preserved.
        let mut slot = Box::new(0x99u64);
        let slot_addr = &mut *slot as *mut u64 as u64;
        env.write_u64(slot_addr, NOT_OBJ);
        let mut cpu = FakeEnv::guest_cpu(slot_addr);
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_destroyWeak", &env));
        assert_eq!(*slot, 0x99);
    }

    #[test]
    fn copy_weak_copies_move_weak_also_zeroes_source() {
        let env = FakeEnv::new(false);
        env.make_object(OBJ);

        // copyWeak: dst = src contents, src untouched, returns contents.
        let mut dst = Box::new(0u64);
        let mut src = Box::new(OBJ);
        let dst_addr = &mut *dst as *mut u64 as u64;
        let src_addr = &mut *src as *mut u64 as u64;
        env.write_u64(src_addr, OBJ);
        let mut cpu = FakeEnv::guest_cpu(dst_addr);
        cpu.x[1] = src_addr;
        assert!(try_handle_objc_retain_weak_with(&mut cpu, "objc_copyWeak", &env));
        assert_eq!(*dst, OBJ);
        assert_eq!(*src, OBJ);
        assert_eq!((cpu.x[0], cpu.pc), (OBJ, LR));

        // moveWeak: additionally zeroes the source slot.
        let mut dst = Box::new(0u64);
        let mut src = Box::new(OBJ);
        let dst_addr = &mut *dst as *mut u64 as u64;
        let src_addr = &mut *src as *mut u64 as u64;
        env.write_u64(src_addr, OBJ);
        let mut cpu = FakeEnv::guest_cpu(dst_addr);
        cpu.x[1] = src_addr;
        assert!(try_handle_objc_retain_weak_with(&mut cpu, "_objc_moveWeak", &env));
        assert_eq!(*dst, OBJ);
        assert_eq!(*src, 0);
        assert_eq!(cpu.x[0], OBJ);

        // Null destination still handled (C checks only x1), returns contents.
        let mut cpu = FakeEnv::guest_cpu(0);
        cpu.x[1] = src_addr;
        env.write_u64(src_addr, OBJ);
        assert!(try_handle_objc_retain_weak_with(&mut cpu, "objc_copyWeak", &env));
        assert_eq!(cpu.x[0], OBJ);

        // Non-guest-like source contents: fall through.
        env.write_u64(src_addr, NOT_OBJ);
        let mut cpu = FakeEnv::guest_cpu(dst_addr);
        cpu.x[1] = src_addr;
        assert!(!try_handle_objc_retain_weak_with(&mut cpu, "objc_moveWeak", &env));
    }

    #[test]
    fn set_property_offset_position_per_variant() {
        let env = FakeEnv::new(false);
        const BLOCKY: u64 = 0x6000_0000_B10C; // guest block pointer value

        // Exact name: offset from x[5]; value stored verbatim (block
        // passthrough under the leak model), x[3] decoy ignored.
        let mut recv = Box::new([0u64; 4]);
        let recv_addr = recv.as_mut_ptr() as u64;
        assert!(recv_addr >= GUEST_OBJ_MIN, "host buffers live above 4 GiB here");
        env.make_object(recv_addr);
        let mut cpu = FakeEnv::guest_cpu(recv_addr);
        cpu.x[2] = BLOCKY;
        cpu.x[3] = 8;
        cpu.x[5] = 16;
        assert!(try_handle_objc_property_with(&mut cpu, "_objc_setProperty", &env));
        assert_eq!(recv[2], BLOCKY);
        assert_eq!(recv[1], 0);
        assert_eq!((cpu.x[0], cpu.pc), (0, LR));

        // Prefixed variant: offset from x[3], x[5] decoy ignored.
        let mut recv = Box::new([0u64; 4]);
        let recv_addr = recv.as_mut_ptr() as u64;
        env.make_object(recv_addr);
        let mut cpu = FakeEnv::guest_cpu(recv_addr);
        cpu.x[2] = BLOCKY;
        cpu.x[3] = 8;
        cpu.x[5] = 24;
        assert!(try_handle_objc_property_with(
            &mut cpu,
            "objc_setProperty_atomic",
            &env
        ));
        assert_eq!(recv[1], BLOCKY);
        assert_eq!(recv[3], 0);
        assert_eq!(cpu.x[0], 0);
    }

    #[test]
    fn get_property_loads_and_overflow_yields_zero() {
        let env = FakeEnv::new(false);
        let mut recv = Box::new([0x11u64, 0x22, 0x33, 0x44]);
        let recv_addr = recv.as_mut_ptr() as u64;
        env.make_object(recv_addr);

        let mut cpu = FakeEnv::guest_cpu(recv_addr);
        cpu.x[2] = 16;
        assert!(try_handle_objc_property_with(&mut cpu, "objc_getProperty", &env));
        assert_eq!((cpu.x[0], cpu.pc), (0x33, LR));

        // Wrapping offset: handled, result 0, no load.
        let mut cpu = FakeEnv::guest_cpu(recv_addr);
        cpu.x[2] = u64::MAX;
        assert!(try_handle_objc_property_with(&mut cpu, "_objc_getPropertyRetained", &env));
        assert_eq!((cpu.x[0], cpu.pc), (0, LR));

        // Wrapping set offset: handled, returns 0, nothing stored.
        let mut cpu = FakeEnv::guest_cpu(recv_addr);
        cpu.x[2] = 0xEE;
        cpu.x[5] = u64::MAX;
        assert!(try_handle_objc_property_with(&mut cpu, "objc_setProperty", &env));
        assert_eq!((cpu.x[0], cpu.pc), (0, LR));
        assert_eq!(*recv, [0x11, 0x22, 0x33, 0x44]);
    }

    #[test]
    fn property_receiver_gate_clauses_and_short_circuit() {
        let env = FakeEnv::new(false);

        // Clause 2: in-regions receiver that is not guest-like. The
        // guest-klass clause must not be consulted.
        let mut recv = Box::new([0u64; 2]);
        let recv_addr = recv.as_mut_ptr() as u64;
        env.add_region(recv_addr, recv_addr + 16);
        let mut cpu = FakeEnv::guest_cpu(recv_addr);
        cpu.x[2] = 0xAB;
        cpu.x[3] = 8;
        assert!(try_handle_objc_property_with(
            &mut cpu,
            "objc_setProperty_atomic",
            &env
        ));
        assert_eq!(recv[1], 0xAB);
        assert!(env.guest_klass_calls.borrow().is_empty());

        // Clause 3: neither guest-like nor in-regions, but a host
        // mirror class with a known guest class behind it.
        let mut recv = Box::new([0u64; 2]);
        let recv_addr = recv.as_mut_ptr() as u64;
        env.guest_klass.borrow_mut().insert(recv_addr, 0x6000_0000_C1A5);
        let mut cpu = FakeEnv::guest_cpu(recv_addr);
        cpu.x[2] = 0xCD;
        cpu.x[3] = 8;
        assert!(try_handle_objc_property_with(
            &mut cpu,
            "objc_setProperty_atomic",
            &env
        ));
        assert_eq!(recv[1], 0xCD);
        let calls = env.guest_klass_calls.borrow().clone();
        assert_eq!(calls, vec![recv_addr]);

        // No clause matches: fall through, registers untouched.
        let mut recv = Box::new([0u64; 2]);
        let recv_addr = recv.as_mut_ptr() as u64;
        let mut cpu = FakeEnv::guest_cpu(recv_addr);
        cpu.x[2] = 0xEF;
        cpu.x[3] = 8;
        assert!(!try_handle_objc_property_with(
            &mut cpu,
            "objc_setProperty_atomic",
            &env
        ));
        assert_eq!(*recv, [0, 0]);
        assert_eq!((cpu.x[0], cpu.pc), (recv_addr, 0xDEAD));

        // Null receiver never matches, and no clause is consulted.
        let mut cpu = FakeEnv::guest_cpu(0);
        assert!(!try_handle_objc_property_with(&mut cpu, "objc_getProperty", &env));
    }

    #[test]
    fn combined_dispatcher_falls_through_for_other_names() {
        let env = FakeEnv::new(false);
        env.make_object(OBJ);
        let mut cpu = FakeEnv::guest_cpu(OBJ);
        assert!(try_handle_objc_property_retain_weak_with(&mut cpu, "objc_retain", &env));
        assert_eq!(cpu.x[0], OBJ);

        let mut cpu = FakeEnv::guest_cpu(OBJ);
        assert!(!try_handle_objc_property_retain_weak_with(&mut cpu, "objc_alloc", &env));
        assert_eq!(cpu.pc, 0xDEAD);
    }

    #[test]
    fn guest_safe_rd64_reads_a_valid_address() {
        // Valid-address path only: no fault, so no handler is needed.
        let v = 0x1122_3344_5566_7788u64;
        let mut out = 0u64;
        assert!(guest_safe_rd64(&v as *const u64 as u64, &mut out));
        assert_eq!(out, v);
    }

    #[test]
    fn guest_klass_of_class_scans_the_mirror_table() {
        // The only test touching the mirror table statics.
        let host_cls = 0x5000usize as *mut c_void;
        let idx = TL_NMIRRORS.load(Ordering::Relaxed);
        assert!(idx < MAX_MIRRORS);
        // SAFETY: this test is the sole writer of the table.
        unsafe {
            ptr::addr_of_mut!(TL_MIRRORS)
                .cast::<TlMirrorEnt>()
                .add(idx)
                .write(TlMirrorEnt {
                    gklass: 0x6000_0000_C1A5,
                    mclass: host_cls,
                });
        }
        TL_NMIRRORS.store(idx + 1, Ordering::Relaxed);
        assert_eq!(tl_guest_klass_of_class(host_cls), 0x6000_0000_C1A5);
        assert_eq!(tl_guest_klass_of_class(ptr::null_mut()), 0);
    }

    #[test]
    fn c_hex_matches_printf_hash_llx() {
        assert_eq!(c_hex(0), "0");
        assert_eq!(c_hex(0x1000), "0x1000");
        assert_eq!(c_hex(0xDEAD_BEEF), "0xdeadbeef");
    }
}
