//! Slice 84 — host proxy objects for guest instances handed to
//! AppKit/host code: `TlGuestProxy` creation, the guest→proxy cache,
//! guest-object detection, and proxy substitution in `objc_msgSend`
//! arguments.
//!
//! C sources ported (all in `src/hostcall.c` unless noted):
//! - `:511-542` — `tl_proxy_class` / `tl_proxy_ivar` statics, the IMP
//!   forward declarations (`tl_forwardImp_fn`, the four proxy IMPs)
//!   and `tl_proxy_ensure_class`: lazily `objc_allocateClassPair` an
//!   `NSObject` subclass named `TlGuestProxy` (extraBytes 0), add the
//!   `tl_guest` ivar (size 8, alignment 3, type `"@"`), resolve the
//!   ivar handle by name via `class_getInstanceVariable`, register
//!   the four IMPs (`forwardInvocation:`/`v@:@`,
//!   `methodSignatureForSelector:`/`@@:@`, `conformsToProtocol:`/`B@:@`,
//!   `isKindOfClass:`/`B@:@`), then `objc_registerClassPair`.
//! - `:732-741` — `tl_proxy_for`: linear guest→proxy cache lookup
//!   over `tl_proxies[4096]`; on miss, ensure the class,
//!   `class_createInstance(cls, 0)`, `object_setIvar` the guest
//!   pointer into `tl_guest` when an ivar handle exists, cache the
//!   pair only while `tl_nproxies < 4096`, and return the instance
//!   (uncached-but-returned once the cache is full).
//! - `:742-746` — `guest_safe_rd64`: `sigsetjmp(g_fault_jb, 1)`-guarded
//!   8-byte read (arm `g_fault_armed`, `memcpy`, disarm; fault → 0).
//! - `:747-763` — `guest_obj_like`: heuristic "could this GP/stack
//!   word be a guest (host-`malloc`'d) object?" — `>= 4 GiB`, in guest
//!   regions or the host malloc/objc zone
//!   `[0x600000000000, 0x800000000000)`, first word (isa) readable and
//!   in regions, excluding guest class structs themselves (a readable
//!   `ro` at `+32` with a readable printable name at `ro+24`).
//! - `:384-390` — `guest_read_objc_str`, the printable-string probe
//!   the class exclusion uses (64-byte buffer at the call site).
//! - `:1357-1358` (inside `try_msgsend`'s host dispatch) — the two
//!   substitution loops: GP registers `gp[2..6]`, then 8-byte words
//!   of `stackbytes[0..nsb]`, replacing each object-like word with
//!   `tl_proxy_for(word)` when a proxy is produced.
//! - Referenced only: the runtime function-pointer typedefs/statics
//!   `:233-267` and `objc_rt_init` `:286-313` (see Deviations/TODOs);
//!   `in_regions`/`rd_mem` (`src/tl.h:53-54`, `src/memory.c`); the
//!   fault globals `g_fault_jb`/`g_fault_armed` (`src/tl.h:40-41`,
//!   `src/memory.c:11-21`); the proxy IMP bodies `:765-898` and the
//!   mirror-class IMP registrations `:614-618` (other slices).
//! - Not ported: the dead `TlProxyEntDummy` typedef (`:543`), all of
//!   `try_msgsend` outside the two substitution loops, and the four
//!   proxy IMP bodies themselves (registered here by symbol only).
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - Creation order and ignored returns: return the cached class
//!   first; require the runtime; `objc_getClass("NSObject")` then
//!   `objc_allocateClassPair(super, "TlGuestProxy", 0)`; add ivar
//!   `tl_guest` (8, 3, `"@"`); look the ivar up by name; add the four
//!   methods in the order above; register the pair last; only then
//!   publish the class. Return values of `class_addIvar`/
//!   `class_addMethod` are ignored exactly as in C, so a rejected
//!   method still yields a registered class.
//! - A failed allocation leaves no published class: the next call
//!   retries creation from `NSObject` (C keeps `tl_proxy_class`
//!   null). The ivar handle is optional: missing
//!   `class_getInstanceVariable` (or a null result) leaves it null
//!   and creation still succeeds.
//! - `tl_proxy_for`: cache hit returns without touching the runtime.
//!   On miss the class is ensured *before* the
//!   `class_createInstance` presence check, so a missing creator
//!   still has the creation side effect. `object_setIvar` runs only
//!   when both the ivar handle and the setter exist. At 4096 cached
//!   pairs a fresh proxy is still created and returned, just never
//!   cached (so repeat calls keep allocating). No eviction, no
//!   validation that a cached guest address is still alive — a
//!   freed-and-recycled guest address returns the stale proxy, as
//!   in C.
//! - `guest_safe_rd64` has no in-regions fast path: every call arms
//!   the fault jump and `memcpy`s 8 bytes; on fault it returns
//!   failure. C quirk preserved: the fault path returns without
//!   clearing `g_fault_armed` (the `siglongjmp` bypasses the disarm),
//!   so the flag stays set until the next guarded copy. See TODO 3.
//! - `guest_obj_like` checks in C order with C short-circuits: the
//!   `< 0x100000000` reject runs before any region query; the region
//!   query runs before the host-zone test; the isa read happens only
//!   after the range filter passes; the class exclusion reads
//!   `v+32` and then `ro+24` (each fault-guarded, unreadable ⇒ 0 ⇒
//!   exclusion skipped) and only counts a *printable, non-empty*
//!   name as a class. `isa` must merely satisfy `in_regions(isa, 1)`.
//! - Substitution: indices 2..6 only (`gp[0]` = receiver/sret and
//!   `gp[1]` = selector are never proxied), then stack words at
//!   8-byte stride while `off + 8 <= nsb` — a trailing partial word
//!   is left byte-identical. GP loop runs before the stack loop. A
//!   null proxy result leaves the original word untouched, and
//!   `tl_proxy_for` is only consulted for object-like words.
//!
//! Deviations from the C (each also marked `DEVIATION:` in code):
//! - D1 missing runtime symbols: C calls the `p_*` pointers
//!   unconditionally after `objc_rt_init` (a missing
//!   `objc_getClass`/`objc_allocateClassPair` is a null call). Rust
//!   checks each pointer it uses and returns `None`/`0` instead.
//!   Identical on any system where libobjc resolves (the only
//!   systems this slice targets).
//! - D2 locking: C's `tl_proxy_class`/`tl_proxy_ivar`/`tl_proxies`
//!   are unlocked statics (racy lazy init; a racing second
//!   `objc_allocateClassPair("TlGuestProxy")` would fail in libobjc).
//!   Rust guards them with `Mutex` and the runtime with `OnceLock`
//!   (which also gives C's tried-once `objc_rt_init` semantics:
//!   a failed first load is never retried). Single-threaded
//!   observable behaviour is unchanged; see TODO 7 for the audit.
//! - D3 runtime subset: `ObjcRuntime::init` resolves only the
//!   symbols this slice calls and its `ready` gate is "all of those
//!   present", instead of C's full `objc_rt_init` gate
//!   (`sel_registerName`, `object_getClass`, `class_getInstanceMethod`,
//!   `method_getTypeEncoding`, `NSGetSizeAndAlignment`). Also, C
//!   re-`dlopen`s libobjc inside `tl_proxy_ensure_class` just for
//!   `class_getInstanceVariable`; here it is resolved once in
//!   `init`. Same symbol, same result on a real libobjc. TODO 2.
//! - D4 defensive guards C lacks: empty buffer in
//!   `guest_read_objc_str` (C would write `buf[-1]`), and `nsb`
//!   clamped to the stack buffer length in substitution (C's caller
//!   guarantees `nsb <= 512`). Unreachable at the C call sites.
//!
//! Integration TODOs:
//! 1. Proxy IMP bodies (`hostcall.c:765-898`:
//!    `tl_proxy_forwardInvocation`, `tl_proxy_methodSignature`,
//!    `tl_proxy_conforms` (always 1), `tl_proxy_isKindOfClass`, plus
//!    `tl_proxy_guest_obj`/`tl_resolve_guest_for_proxy`) are a
//!    separate slice. This file only *registers* them, via the
//!    extern symbols in `ProxyImps::c_symbols` (`:513-517` there are
//!    likewise only declarations). Do not substitute stubs: with
//!    real bodies missing the class registers but forwarding to
//!    guest IMPs does not happen.
//! 2. Merge `ObjcRuntime` with the shared `objc_rt_init` port
//!    (`hostcall.c:232-313`, the msgSend-bridging slice): one
//!    `dlopen("/usr/lib/libobjc.A.dylib")`, one symbol table, and
//!    restore C's ready gate including the CoreFoundation
//!    `NSGetSizeAndAlignment` lookup (D3). The mirror-class slice
//!    reuses `ProxyImps::c_symbols()` for its duplicate
//!    registrations at `hostcall.c:614-618`.
//! 3. Fault-unification (the slice-20 problem, same shape): the
//!    `FAULT_JB`/`FAULT_ARMED` mirrors below are *not* C's
//!    `g_fault_jb`/`g_fault_armed`. Until they are unified (one
//!    thread-local pair, and the installed `fault_handler` from
//!    `memory.c:15` long-jumping to that same buffer), the fault
//!    path of `guest_safe_rd64` is only correct when the Rust
//!    handler of slice 01/20 is the installed one. Decide also
//!    whether to clear `armed` on the fault path; C leaves it set.
//! 4. `in_regions` / `rd_mem` / `guest_read_objc_str` stay C-owned
//!    for now; the `*_with` cores below exist so the logic is
//!    testable without them. At integration the real wrappers call
//!    the memory slice directly and the adapters go away.
//! 5. Call `substitute_proxies` from `try_msgsend` at the C position
//!    (`hostcall.c:1357`, after GP/stack marshaling, before
//!    `tl_host_call_fp` at `:1361`). The rest of `try_msgsend`
//!    (guest-native dispatch, signature-driven marshaling) is not
//!    this slice.
//! 6. `tl_proxy_guest_obj` here covers only the `TlGuestProxy` ivar
//!    path (`hostcall.c:769-772`); `tl_resolve_guest_for_proxy`
//!    (`:773-780`) additionally resolves mirror-class instances via
//!    `tl_guest_klass_of_class` and belongs with the IMP slice.
//! 7. Lock audit (D2): the global wrappers hold the cache/state
//!    mutexes across libobjc calls (allocate/create/setIvar). Audit
//!    that no libobjc callback path re-enters `tl_proxy_for` on the
//!    same thread (it would deadlock where C merely raced).

use std::cell::{Cell, UnsafeCell};
use std::ffi::{c_char, c_int, c_long, c_void};
use std::ptr;
use std::sync::{Mutex, MutexGuard, OnceLock};

// ---------------------------------------------------------------------------
// Constants (hostcall.c:524-538, 544, 1357-1358)
// ---------------------------------------------------------------------------

/// `tl_proxy_ensure_class`: superclass name and new class name.
pub const PROXY_SUPERCLASS_NAME: &[u8] = b"NSObject\0";
pub const PROXY_CLASS_NAME: &[u8] = b"TlGuestProxy\0";
/// The stored guest pointer ivar: `class_addIvar(cls, "tl_guest", 8, 3, "@")`.
pub const PROXY_IVAR_NAME: &[u8] = b"tl_guest\0";
pub const PROXY_IVAR_SIZE: usize = 8;
/// Alignment 3 = 2^3 = 8 bytes, as passed verbatim in C.
pub const PROXY_IVAR_ALIGN: u8 = 3;
pub const PROXY_IVAR_TYPE: &[u8] = b"@\0";

/// Method registrations, C order (`hostcall.c:535-538`): (selector, types).
/// The IMPs themselves come from `ProxyImps` (TODO 1).
pub const PROXY_METHODS: [(&[u8], &[u8]); 4] = [
    (b"forwardInvocation:\0", b"v@:@\0"),
    (b"methodSignatureForSelector:\0", b"@@:@\0"),
    (b"conformsToProtocol:\0", b"B@:@\0"),
    (b"isKindOfClass:\0", b"B@:@\0"),
];

/// `tl_proxies[4096]` capacity (`hostcall.c:544`).
pub const MAX_PROXIES: usize = 4096;

/// GP substitution window: `for (i = 2; i < 6; i++)` (`hostcall.c:1357`).
/// `gp[0]` (receiver / sret) and `gp[1]` (selector) are never proxied.
pub const PROXY_GP_FIRST: usize = 2;
pub const PROXY_GP_END: usize = 6;

/// `guest_obj_like` range filter (`hostcall.c:748-749`).
pub const OBJ_LIKE_MIN: u64 = 0x1_0000_0000;
pub const HOST_ZONE_LO: u64 = 0x6000_0000_0000;
pub const HOST_ZONE_HI: u64 = 0x8000_0000_0000;

/// Buffer size of the class-name probe in `guest_obj_like` (`char nm[64]`).
pub const CLASS_NAME_BUF: usize = 64;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
pub const RTLD_NOW: c_int = 2;
#[cfg(target_os = "macos")]
pub const RTLD_GLOBAL: c_int = 8;
#[cfg(not(target_os = "macos"))]
pub const RTLD_NOW: c_int = 2;
#[cfg(not(target_os = "macos"))]
pub const RTLD_GLOBAL: c_int = 256;

// `hostcall.c:769-772`'s companions live in the IMP slice; these four
// are the IMP *symbols* this slice registers (`hostcall.c:513-517`
// forward declarations, `:535-538` registrations). Bodies: TODO 1.
extern "C" {
    #[link_name = "tl_proxy_forwardInvocation"]
    fn tl_proxy_forward_invocation(
        self_: *mut c_void,
        cmd: *mut c_void,
        inv: *mut c_void,
    ) -> *mut c_void;
    #[link_name = "tl_proxy_methodSignature"]
    fn tl_proxy_method_signature(
        self_: *mut c_void,
        cmd: *mut c_void,
        sel: *mut c_void,
    ) -> *mut c_void;
    #[link_name = "tl_proxy_conforms"]
    fn tl_proxy_conforms(self_: *mut c_void, cmd: *mut c_void, proto: *mut c_void) -> c_long;
    #[link_name = "tl_proxy_isKindOfClass"]
    fn tl_proxy_is_kind_of_class(self_: *mut c_void, cmd: *mut c_void, cls: *mut c_void) -> c_long;

    /// libc `dlopen`/`dlsym` — the mechanism `objc_rt_init`
    /// (`hostcall.c:289-310`) uses for every runtime entry point.
    fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;

    /// `memory.c` region query (`tl.h:53`): is `[addr, addr+size)`
    /// inside one guest region? Stays C-owned (TODO 4).
    fn in_regions(addr: u64, size: u64) -> bool;
    /// `memory.c` guest read (`tl.h:54`): `size` is 1, 2, 4 or 8.
    fn rd_mem(addr: u64, size: c_int) -> u64;

    /// POSIX `sigsetjmp` for the fault-guarded read (slice 20 idiom).
    fn sigsetjmp(env: *mut SigJmpBuf, savemask: c_int) -> c_int;
}

/// Static NUL-terminated string → `const char *`, no allocation.
fn static_cstr(s: &'static [u8]) -> *const c_char {
    s.as_ptr() as *const c_char
}

// ---------------------------------------------------------------------------
// ObjC runtime pointers used by this slice (hostcall.c:233-261 subset)
// ---------------------------------------------------------------------------

/// Opaque ObjC objects/handles; C uses `void *` for all of these.
pub type Sel = *mut c_void;
pub type ObjcClass = *mut c_void;
pub type Ivar = *mut c_void;

pub type TlSelRegisterNameFn = unsafe extern "C" fn(*const c_char) -> Sel;
pub type TlObjcGetClassFn = unsafe extern "C" fn(*const c_char) -> ObjcClass;
pub type TlAllocateClassPairFn = unsafe extern "C" fn(ObjcClass, *const c_char, usize) -> ObjcClass;
pub type TlClassAddIvarFn =
    unsafe extern "C" fn(ObjcClass, *const c_char, usize, u8, *const c_char) -> c_int;
pub type TlClassAddMethodFn =
    unsafe extern "C" fn(ObjcClass, Sel, *const c_void, *const c_char) -> c_int;
pub type TlRegisterClassPairFn = unsafe extern "C" fn(ObjcClass);
pub type TlClassCreateInstanceFn = unsafe extern "C" fn(ObjcClass, usize) -> *mut c_void;
pub type TlObjectSetIvarFn = unsafe extern "C" fn(*mut c_void, Ivar, *mut c_void);
pub type TlObjectGetIvarFn = unsafe extern "C" fn(*mut c_void, Ivar) -> *mut c_void;
pub type TlClassGetInstanceVariableFn = unsafe extern "C" fn(ObjcClass, *const c_char) -> Ivar;

/// The `p_*` pointers `tl_proxy_ensure_class` / `tl_proxy_for` /
/// `tl_proxy_guest_obj` call, resolved from
/// `/usr/lib/libobjc.A.dylib` exactly once. DEVIATION (D3): only
/// this slice's subset — merge with the full `objc_rt_init` table
/// at integration (TODO 2).
#[derive(Clone, Copy, Debug, Default)]
pub struct ObjcRuntime {
    pub sel_register_name: Option<TlSelRegisterNameFn>,
    pub objc_get_class: Option<TlObjcGetClassFn>,
    pub allocate_class_pair: Option<TlAllocateClassPairFn>,
    pub class_add_ivar: Option<TlClassAddIvarFn>,
    pub class_add_method: Option<TlClassAddMethodFn>,
    pub register_class_pair: Option<TlRegisterClassPairFn>,
    pub class_create_instance: Option<TlClassCreateInstanceFn>,
    pub object_set_ivar: Option<TlObjectSetIvarFn>,
    pub object_get_ivar: Option<TlObjectGetIvarFn>,
    /// C fetches this ad hoc inside `tl_proxy_ensure_class`
    /// (`hostcall.c:529-533`); resolved here in `init` (D3). Optional:
    /// absence only loses the ivar handle, never the class.
    pub class_get_instance_variable: Option<TlClassGetInstanceVariableFn>,
}

/// Resolve one symbol; null ⇒ `None`. Mirrors the `dlsym` casts in
/// `objc_rt_init` (`hostcall.c:290-310`).
fn load_symbol<T: Copy>(handle: *mut c_void, name: &'static [u8]) -> Option<T> {
    // SAFETY: `handle` is a live dlopen handle (or null, checked by caller
    // paths); `name` is a static NUL-terminated string. The returned
    // pointer is only transmuted to the caller's fn-pointer type, whose
    // size is pointer-sized, matching C's cast of the `dlsym` result.
    let p = unsafe { dlsym(handle, static_cstr(name)) };
    if p.is_null() {
        None
    } else {
        // SAFETY: see above; `p`'s bytes are read as a `T` (a fn pointer).
        Some(unsafe { std::mem::transmute_copy(&p) })
    }
}

impl ObjcRuntime {
    /// Port of the loading half of `objc_rt_init` for this slice's
    /// symbols (`hostcall.c:289-310`): one `dlopen` of
    /// `/usr/lib/libobjc.A.dylib` with `RTLD_NOW|RTLD_GLOBAL`, handle
    /// deliberately never closed (C never closes it either). A failed
    /// `dlopen` yields an all-`None` table, permanently, mirroring
    /// `objc_rt_tried` (`:286-288`) through the `OnceLock` wrapper.
    pub fn init() -> Self {
        // SAFETY: static path string; constant flags. Null on failure.
        let lo = unsafe {
            dlopen(
                static_cstr(b"/usr/lib/libobjc.A.dylib\0"),
                RTLD_NOW | RTLD_GLOBAL,
            )
        };
        if lo.is_null() {
            return Self::default();
        }
        Self {
            sel_register_name: load_symbol(lo, b"sel_registerName\0"),
            objc_get_class: load_symbol(lo, b"objc_getClass\0"),
            allocate_class_pair: load_symbol(lo, b"objc_allocateClassPair\0"),
            class_add_ivar: load_symbol(lo, b"class_addIvar\0"),
            class_add_method: load_symbol(lo, b"class_addMethod\0"),
            register_class_pair: load_symbol(lo, b"objc_registerClassPair\0"),
            class_create_instance: load_symbol(lo, b"class_createInstance\0"),
            object_set_ivar: load_symbol(lo, b"object_setIvar\0"),
            object_get_ivar: load_symbol(lo, b"object_getIvar\0"),
            class_get_instance_variable: load_symbol(lo, b"class_getInstanceVariable\0"),
        }
    }

    /// Everything `tl_proxy_ensure_class_with` calls unconditionally.
    /// DEVIATION (D1/D3): C's gate is `objc_rt_init()`'s ready test
    /// (five unrelated symbols — TODO 2); the pointers used here are
    /// additionally null-checked at each call site instead of being
    /// called through null when `dlsym` missed.
    pub fn ready_for_proxy_creation(&self) -> bool {
        self.sel_register_name.is_some()
            && self.objc_get_class.is_some()
            && self.allocate_class_pair.is_some()
            && self.class_add_ivar.is_some()
            && self.class_add_method.is_some()
            && self.register_class_pair.is_some()
    }
}

// ---------------------------------------------------------------------------
// TlGuestProxy IMP registrations (hostcall.c:511-518)
// ---------------------------------------------------------------------------

/// IMP addresses registered on `TlGuestProxy`, in C registration
/// order. `c_symbols()` binds the real IMP-slice symbols (TODO 1);
/// tests bind local dummies.
#[derive(Clone, Copy, Debug)]
pub struct ProxyImps {
    pub forward_invocation: *const c_void,
    pub method_signature: *const c_void,
    pub conforms: *const c_void,
    pub is_kind_of_class: *const c_void,
}

impl ProxyImps {
    /// The `tl_proxy_forwardInvocation` etc. addresses the C code
    /// casts to `(void*)` at `hostcall.c:535-538`.
    pub fn c_symbols() -> Self {
        Self {
            forward_invocation: tl_proxy_forward_invocation as *const () as *const c_void,
            method_signature: tl_proxy_method_signature as *const () as *const c_void,
            conforms: tl_proxy_conforms as *const () as *const c_void,
            is_kind_of_class: tl_proxy_is_kind_of_class as *const () as *const c_void,
        }
    }

    fn in_order(&self) -> [*const c_void; 4] {
        [
            self.forward_invocation,
            self.method_signature,
            self.conforms,
            self.is_kind_of_class,
        ]
    }
}

/// Mirrors the statics `tl_proxy_class` / `tl_proxy_ivar`
/// (`hostcall.c:511-512`): null until the class exists; the ivar may
/// legitimately stay null after a successful creation.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProxyClassState {
    pub class: ObjcClass,
    pub ivar: Ivar,
}

// The raw ObjC pointers are only ever dereferenced by libobjc calls
// made under this slice's mutexes (see the global binding); moving
// the state between threads between those calls is sound.
unsafe impl Send for ProxyClassState {}
unsafe impl Sync for ProxyClassState {}

/// Port of `tl_proxy_ensure_class` (`hostcall.c:519-542`) over an
/// explicit runtime/state pair, so the creation sequence is testable
/// with a fake runtime. Ignored returns and ordering match C (see
/// the header comment); the only Rust additions are the D1 null
/// checks on the function pointers themselves.
pub fn tl_proxy_ensure_class_with(
    rt: &ObjcRuntime,
    imps: &ProxyImps,
    state: &mut ProxyClassState,
) -> Option<ObjcClass> {
    if !state.class.is_null() {
        return Some(state.class);
    }
    if !rt.ready_for_proxy_creation() {
        return None;
    }
    // SAFETY: each pointer checked by `ready_for_proxy_creation` above;
    // name strings are static NUL-terminated literals; class/sel
    // arguments are libobjc handles returned by earlier calls here.
    let nsobject = unsafe { rt.objc_get_class.unwrap()(static_cstr(PROXY_SUPERCLASS_NAME)) };
    if nsobject.is_null() {
        return None;
    }
    let cls =
        unsafe { rt.allocate_class_pair.unwrap()(nsobject, static_cstr(PROXY_CLASS_NAME), 0) };
    if cls.is_null() {
        return None;
    }
    // Return ignored, as in C.
    let _ = unsafe {
        rt.class_add_ivar.unwrap()(
            cls,
            static_cstr(PROXY_IVAR_NAME),
            PROXY_IVAR_SIZE,
            PROXY_IVAR_ALIGN,
            static_cstr(PROXY_IVAR_TYPE),
        )
    };
    // Find ivar handle by name for reliable get/set (C:529-533). If the
    // resolver or the lookup is unavailable the handle stays null and
    // creation proceeds, exactly like C leaving `tl_proxy_ivar` null.
    let ivar = match rt.class_get_instance_variable {
        // SAFETY: `cls` is the just-allocated class; static name string.
        Some(f) => unsafe { f(cls, static_cstr(PROXY_IVAR_NAME)) },
        None => ptr::null_mut(),
    };
    let sel_register = rt.sel_register_name.unwrap();
    let add_method = rt.class_add_method.unwrap();
    for ((sel_name, types), imp) in PROXY_METHODS.iter().zip(imps.in_order()) {
        // SAFETY: `cls` alive; sel/type strings static; `imp` is an IMP
        // function address (C's `(void*)tl_proxy_*` casts). Return
        // ignored, as in C.
        let sel = unsafe { sel_register(static_cstr(sel_name)) };
        let _ = unsafe { add_method(cls, sel, imp, static_cstr(types)) };
    }
    // SAFETY: `cls` is the unregistered pair built above.
    unsafe { rt.register_class_pair.unwrap()(cls) };
    state.class = cls;
    state.ivar = ivar;
    Some(cls)
}

// ---------------------------------------------------------------------------
// Guest → proxy cache (hostcall.c:543-545, 732-741)
// ---------------------------------------------------------------------------

/// One `tl_proxies[]` entry. (C's `TlProxyEntDummy` at `:543` is a
/// dead typedef and is not ported.)
#[derive(Clone, Copy, Debug)]
pub struct ProxyEnt {
    pub guest: u64,
    pub proxy: *mut c_void,
}

// Only the address value is stored here; libobjc dereferences it
// under the cache mutex in the global binding (see ProxyClassState).
unsafe impl Send for ProxyEnt {}
unsafe impl Sync for ProxyEnt {}

/// The fixed-capacity cache: `tl_proxies[4096]` + `tl_nproxies`.
/// `capacity` is a field only so tests can exercise the at-cap path
/// with a tiny table; production always uses `MAX_PROXIES`.
#[derive(Debug)]
pub struct ProxyCache {
    entries: Vec<ProxyEnt>,
    capacity: usize,
}

impl ProxyCache {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            capacity: MAX_PROXIES,
        }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::new(),
            capacity,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_full(&self) -> bool {
        self.entries.len() >= self.capacity
    }

    /// Linear scan, first match wins (`hostcall.c:733`).
    pub fn lookup(&self, guest: u64) -> Option<*mut c_void> {
        self.entries
            .iter()
            .find(|e| e.guest == guest)
            .map(|e| e.proxy)
    }

    /// Append only while `tl_nproxies < 4096` (`hostcall.c:739`);
    /// returns whether the pair was cached. C silently leaves a
    /// full-cache pair uncached; the caller still returns the proxy.
    pub fn insert(&mut self, guest: u64, proxy: *mut c_void) -> bool {
        if self.is_full() {
            return false;
        }
        self.entries.push(ProxyEnt { guest, proxy });
        true
    }
}

impl Default for ProxyCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Port of `tl_proxy_for` (`hostcall.c:732-741`) over explicit
/// runtime/state/cache. Order preserved: lookup → ensure class →
/// creator-presence check → create → set `tl_guest` ivar if possible
/// → cache if room → return the instance either way.
pub fn tl_proxy_for_with(
    rt: &ObjcRuntime,
    imps: &ProxyImps,
    state: &mut ProxyClassState,
    cache: &mut ProxyCache,
    guestobj: u64,
) -> Option<*mut c_void> {
    if let Some(proxy) = cache.lookup(guestobj) {
        return Some(proxy);
    }
    let cls = tl_proxy_ensure_class_with(rt, imps, state)?;
    let create = rt.class_create_instance?;
    // SAFETY: `cls` is a registered class from `tl_proxy_ensure_class_with`.
    let inst = unsafe { create(cls, 0) };
    if inst.is_null() {
        return None;
    }
    if !state.ivar.is_null() {
        if let Some(set_ivar) = rt.object_set_ivar {
            // SAFETY: `inst` was just created by `class_createInstance`
            // on this class; `state.ivar` is that class's `tl_guest`
            // handle; the value is the raw guest address, as in C.
            unsafe { set_ivar(inst, state.ivar, guestobj as *mut c_void) };
        }
    }
    let _ = cache.insert(guestobj, inst);
    Some(inst)
}

/// Port of `tl_proxy_guest_obj` (`hostcall.c:769-772`): the guest
/// pointer stored in a proxy's `tl_guest` ivar, or 0 without one.
/// (Mirror-instance resolution is the IMP slice's — TODO 6.)
pub fn tl_proxy_guest_obj_with(
    rt: &ObjcRuntime,
    state: &ProxyClassState,
    self_: *mut c_void,
) -> u64 {
    if state.ivar.is_null() {
        return 0;
    }
    match rt.object_get_ivar {
        // SAFETY: caller passes a `TlGuestProxy` instance (or at least
        // an object whose class has this ivar), as at the C call sites.
        Some(f) => (unsafe { f(self_, state.ivar) }) as usize as u64,
        None => 0,
    }
}

// ---------------------------------------------------------------------------
// Fault-guarded reads (hostcall.c:742-746; fault state tl.h:40-41)
// ---------------------------------------------------------------------------

/// Opaque sigjmp_buf storage, over-allocated for Darwin arm64
/// (slice 20 idiom). TODO 3: unify with C's `g_fault_jb`.
#[repr(C, align(8))]
pub struct SigJmpBuf {
    words: [u64; 32],
}

impl SigJmpBuf {
    const fn zeroed() -> Self {
        SigJmpBuf { words: [0; 32] }
    }
}

thread_local! {
    /// Mirrors `g_fault_jb` (`memory.c:11`). TODO 3.
    static FAULT_JB: UnsafeCell<SigJmpBuf> = UnsafeCell::new(SigJmpBuf::zeroed());
    /// Mirrors `g_fault_armed` (`memory.c:11`). TODO 3.
    static FAULT_ARMED: crate::glue::VolCell<bool> = crate::glue::VolCell::new(false);
}

/// Port of `guest_safe_rd64` (`hostcall.c:742-746`): returns the
/// 8 bytes at `addr` as a `u64`, or `None` if the read faults.
///
/// # Safety (at the call site)
/// `addr` is a raw guest/host address copied from exactly as C's
/// `memcpy` does; the fault guard only protects against SIGSEGV/
/// SIGBUS delivered to an installed handler that long-jumps to
/// `FAULT_JB` (TODO 3 — the C `fault_handler` jumps to C's buffer,
/// so until unification the Rust handler of slices 01/20 must be
/// the installed one).
pub fn guest_safe_rd64(addr: u64) -> Option<u64> {
    let jb = FAULT_JB.with(|b| b.get());
    // SAFETY: `jb` is this thread's SigJmpBuf; sigsetjmp returns 0
    // here or via siglongjmp from the fault handler. `addr` is not
    // modified after this call, so its value survives a longjmp
    // back, as POSIX requires. Locals read after a fault return are
    // not used on that path (mirrors the C control flow, including
    // leaving `FAULT_ARMED` set on fault — preserved quirk, TODO 3).
    let jumped = unsafe { sigsetjmp(jb, 1) };
    if jumped != 0 {
        return None;
    }
    FAULT_ARMED.with(|f| f.set(true));
    let mut out = 0u64;
    // SAFETY: raw 8-byte copy from `addr`, exactly C's memcpy; the
    // armed fault guard above is what makes a bad `addr` survivable
    // (with a correctly installed handler — TODO 3).
    unsafe {
        ptr::copy_nonoverlapping(addr as *const u8, ptr::addr_of_mut!(out) as *mut u8, 8);
    }
    FAULT_ARMED.with(|f| f.set(false));
    Some(out)
}

// ---------------------------------------------------------------------------
// Guest ObjC string probe (hostcall.c:384-390)
// ---------------------------------------------------------------------------

/// Core of `guest_read_objc_str` with the memory predicates injected
/// (slice 54 pattern; TODO 4). Semantics byte-for-byte C's:
/// rejects null/unmapped starts without touching `buf`; copies
/// printable ASCII (32..=126; bytes ≥ 0x80 are negative as C `char`
/// and reject the same way); NUL or a non-printable after ≥1 char
/// terminates success; a non-printable first char fails leaving
/// `buf` untouched; the last buffer byte is always NUL-terminated
/// on non-early-return paths; success iff at least one char copied.
/// DEVIATION (D4): empty `buf` fails instead of C's `buf[-1]` write.
pub fn guest_read_objc_str_with<F, G>(
    ptr: u64,
    buf: &mut [u8],
    mut in_regions_fn: F,
    mut rd_mem_fn: G,
) -> bool
where
    F: FnMut(u64, u64) -> bool,
    G: FnMut(u64, u64) -> u64,
{
    if buf.is_empty() || ptr == 0 || !in_regions_fn(ptr, 1) {
        return false;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let c = rd_mem_fn(ptr.wrapping_add(i as u64), 1) as u8;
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

/// `guest_read_objc_str` against the C-owned memory helpers (TODO 4).
pub fn guest_read_objc_str(ptr: u64, buf: &mut [u8]) -> bool {
    guest_read_objc_str_with(
        ptr,
        buf,
        |a, s| {
            // SAFETY: plain integers into the C region query.
            unsafe { in_regions(a, s) }
        },
        |a, s| {
            // SAFETY: `s` is 1 at every call site here; `rd_mem` reads
            // guest memory (its own fault path, as in C).
            unsafe { rd_mem(a, s as c_int) }
        },
    )
}

// ---------------------------------------------------------------------------
// Guest-object detection (hostcall.c:747-763)
// ---------------------------------------------------------------------------

/// Core of `guest_obj_like` with the memory predicates injected, in
/// C order and with C short-circuits (see header). `read_objc_str`
/// receives the 64-byte class-name buffer of the C call site.
pub fn guest_obj_like_with<F, G, H>(
    v: u64,
    mut in_regions_fn: F,
    mut safe_rd64_fn: G,
    mut read_objc_str_fn: H,
) -> bool
where
    F: FnMut(u64, u64) -> bool,
    G: FnMut(u64) -> Option<u64>,
    H: FnMut(u64, &mut [u8]) -> bool,
{
    if v < OBJ_LIKE_MIN {
        return false;
    }
    // Host malloc/objc heap zones only; FP bit-patterns in GP slots
    // excluded (C comment, hostcall.c:749).
    if !in_regions_fn(v, 8) && !(HOST_ZONE_LO..HOST_ZONE_HI).contains(&v) {
        return false;
    }
    let isa = match safe_rd64_fn(v) {
        Some(isa) => isa,
        None => return false,
    };
    if isa == 0 || !in_regions_fn(isa, 1) {
        return false;
    }
    // Exclude guest class structs themselves: a class has
    // `ro = *(v + 32)` with a name at `ro + 24` that reads as a
    // printable string. Any unreadable link ⇒ not excluded.
    let ro = safe_rd64_fn(v.wrapping_add(32)).unwrap_or(0);
    if ro != 0 && in_regions_fn(ro, 32) {
        let np = safe_rd64_fn(ro.wrapping_add(24)).unwrap_or(0);
        if np != 0 && in_regions_fn(np, 1) {
            let mut nm = [0u8; CLASS_NAME_BUF];
            if read_objc_str_fn(np, &mut nm) {
                return false;
            }
        }
    }
    true
}

/// Port of `guest_obj_like` (`hostcall.c:747-763`) against the
/// C-owned region registry and the fault-guarded read above.
pub fn guest_obj_like(v: u64) -> bool {
    guest_obj_like_with(
        v,
        |a, s| {
            // SAFETY: plain integers into the C region query.
            unsafe { in_regions(a, s) }
        },
        guest_safe_rd64,
        guest_read_objc_str,
    )
}

// ---------------------------------------------------------------------------
// Proxy substitution in msgSend arguments (hostcall.c:1357-1358)
// ---------------------------------------------------------------------------

/// The GP loop (`hostcall.c:1357`): indices 2..6 of the marshaled
/// host-call GP array, replaced in place. A `None` proxy leaves the
/// original word untouched.
pub fn substitute_proxies_in_gp_with<F, G>(gp: &mut [u64; 6], mut is_obj_like: F, mut proxy_for: G)
where
    F: FnMut(u64) -> bool,
    G: FnMut(u64) -> Option<*mut c_void>,
{
    for i in PROXY_GP_FIRST..PROXY_GP_END.min(gp.len()) {
        if is_obj_like(gp[i]) {
            if let Some(px) = proxy_for(gp[i]) {
                gp[i] = px as usize as u64;
            }
        }
    }
}

/// The stack loop (`hostcall.c:1358`): 8-byte words of
/// `stackbytes[..nsb]` at 8-byte stride, only full words
/// (`off + 8 <= nsb`). Words are read/written little-endian,
/// matching C's `memcpy` on this host. DEVIATION (D4): `nsb` is
/// clamped to the buffer length (C's caller guarantees it).
pub fn substitute_proxies_in_stackbytes_with<F, G>(
    stackbytes: &mut [u8],
    nsb: usize,
    mut is_obj_like: F,
    mut proxy_for: G,
) where
    F: FnMut(u64) -> bool,
    G: FnMut(u64) -> Option<*mut c_void>,
{
    let nsb = nsb.min(stackbytes.len());
    let mut off = 0usize;
    while off + 8 <= nsb {
        let w = u64::from_le_bytes(stackbytes[off..off + 8].try_into().unwrap());
        if is_obj_like(w) {
            if let Some(px) = proxy_for(w) {
                let pw = px as usize as u64;
                stackbytes[off..off + 8].copy_from_slice(&pw.to_le_bytes());
            }
        }
        off += 8;
    }
}

/// Both loops in C order (GP first, then stack), as at
/// `hostcall.c:1357-1358`.
pub fn substitute_proxies_with<F, G>(
    gp: &mut [u64; 6],
    stackbytes: &mut [u8],
    nsb: usize,
    mut is_obj_like: F,
    mut proxy_for: G,
) where
    F: FnMut(u64) -> bool,
    G: FnMut(u64) -> Option<*mut c_void>,
{
    substitute_proxies_in_gp_with(gp, &mut is_obj_like, &mut proxy_for);
    substitute_proxies_in_stackbytes_with(stackbytes, nsb, is_obj_like, proxy_for);
}

/// `substitute_proxies_with` against the real detection/cache.
/// Call at the C position inside `try_msgsend` (TODO 5).
pub fn substitute_proxies(gp: &mut [u64; 6], stackbytes: &mut [u8], nsb: usize) {
    substitute_proxies_with(gp, stackbytes, nsb, guest_obj_like, tl_proxy_for)
}

// ---------------------------------------------------------------------------
// Global binding over the C statics (DEVIATION D2: locked, TODO 7)
// ---------------------------------------------------------------------------

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Recover from poisoning: the protected state is plain pointers /
    // a Vec of pairs, so a panicked holder leaves it usable, and
    // refusing to proceed would diverge further from C.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

static OBJC_RUNTIME: OnceLock<ObjcRuntime> = OnceLock::new();
static PROXY_CLASS_STATE: Mutex<ProxyClassState> = Mutex::new(ProxyClassState {
    class: ptr::null_mut(),
    ivar: ptr::null_mut(),
});
static PROXY_CACHE: Mutex<ProxyCache> = Mutex::new(ProxyCache::new());

/// The process-wide runtime table; loaded once, never retried
/// (C's `objc_rt_tried`, `hostcall.c:286-288`).
pub fn objc_runtime() -> &'static ObjcRuntime {
    OBJC_RUNTIME.get_or_init(ObjcRuntime::init)
}

/// Port of `tl_proxy_ensure_class` (`hostcall.c:519-542`) against
/// the global state. Returns the class, or `None` where C returns
/// NULL (runtime not ready, no `NSObject`, allocation failed).
pub fn tl_proxy_ensure_class() -> Option<ObjcClass> {
    let mut state = lock(&PROXY_CLASS_STATE);
    tl_proxy_ensure_class_with(objc_runtime(), &ProxyImps::c_symbols(), &mut state)
}

/// Port of `tl_proxy_for` (`hostcall.c:732-741`) against the global
/// state. Lock order is cache → class-state everywhere (TODO 7).
pub fn tl_proxy_for(guestobj: u64) -> Option<*mut c_void> {
    let mut cache = lock(&PROXY_CACHE);
    let mut state = lock(&PROXY_CLASS_STATE);
    tl_proxy_for_with(
        objc_runtime(),
        &ProxyImps::c_symbols(),
        &mut state,
        &mut cache,
        guestobj,
    )
}

/// Port of `tl_proxy_guest_obj` (`hostcall.c:769-772`) against the
/// global state.
pub fn tl_proxy_guest_obj(self_: *mut c_void) -> u64 {
    let state = lock(&PROXY_CLASS_STATE);
    tl_proxy_guest_obj_with(objc_runtime(), &state, self_)
}

// ---------------------------------------------------------------------------
// Tests: fake runtime / fake memory. The real-runtime paths
// (`ObjcRuntime::init`, the global wrappers, `guest_obj_like`) are
// exercised only where they need no C registry: `guest_safe_rd64`
// on known-valid memory.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::CStr;

    // --- fake libobjc -------------------------------------------------------

    thread_local! {
        static EVENTS: std::cell::RefCell<Vec<String>> =
            std::cell::RefCell::new(Vec::new());
        static NEXT_INST: Cell<usize> = Cell::new(0);
    }

    fn record(s: String) {
        EVENTS.with(|e| e.borrow_mut().push(s));
    }
    fn reset_events() {
        EVENTS.with(|e| e.borrow_mut().clear());
        NEXT_INST.with(|n| n.set(0));
    }
    /// Clear recorded events only (instance counter keeps running, so
    /// later fake instances stay distinct from earlier ones).
    fn clear_events() {
        EVENTS.with(|e| e.borrow_mut().clear());
    }
    fn events() -> Vec<String> {
        EVENTS.with(|e| e.borrow().clone())
    }
    fn cstr(p: *const c_char) -> String {
        // SAFETY: test fakes only ever receive static/existing strings.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
    fn px(p: *const c_void) -> usize {
        p as usize
    }

    unsafe extern "C" fn fake_sel_register_name(name: *const c_char) -> Sel {
        let s = cstr(name);
        record(format!("sel_registerName({s})"));
        // Leak a copy so the fake sel reads back as its name string.
        std::ffi::CString::new(s).unwrap().into_raw() as *mut c_void
    }
    unsafe extern "C" fn fake_objc_get_class(name: *const c_char) -> ObjcClass {
        let s = cstr(name);
        record(format!("objc_getClass({s})"));
        if s == "NSObject" {
            0xA000usize as *mut c_void
        } else {
            ptr::null_mut()
        }
    }
    unsafe extern "C" fn fake_allocate_class_pair(
        super_: ObjcClass,
        name: *const c_char,
        extra: usize,
    ) -> ObjcClass {
        record(format!(
            "objc_allocateClassPair(super={:#x} name={} extra={extra})",
            px(super_),
            cstr(name)
        ));
        0xB000usize as *mut c_void
    }
    unsafe extern "C" fn fake_allocate_class_pair_null(
        _super: ObjcClass,
        _name: *const c_char,
        _extra: usize,
    ) -> ObjcClass {
        record("objc_allocateClassPair(->null)".to_string());
        ptr::null_mut()
    }
    unsafe extern "C" fn fake_class_add_ivar(
        _cls: ObjcClass,
        name: *const c_char,
        size: usize,
        align: u8,
        ty: *const c_char,
    ) -> c_int {
        record(format!(
            "class_addIvar(name={} size={size} align={align} type={})",
            cstr(name),
            cstr(ty)
        ));
        1
    }
    unsafe extern "C" fn fake_class_get_instance_variable(
        _cls: ObjcClass,
        name: *const c_char,
    ) -> Ivar {
        let s = cstr(name);
        record(format!("class_getInstanceVariable({s})"));
        if s == "tl_guest" {
            0xC000usize as *mut c_void
        } else {
            ptr::null_mut()
        }
    }
    unsafe extern "C" fn fake_class_add_method(
        _cls: ObjcClass,
        sel: Sel,
        imp: *const c_void,
        types: *const c_char,
    ) -> c_int {
        record(format!(
            "class_addMethod(sel={} imp={:#x} types={})",
            cstr(sel as *const c_char),
            px(imp),
            cstr(types)
        ));
        1
    }
    unsafe extern "C" fn fake_register_class_pair(_cls: ObjcClass) {
        record("objc_registerClassPair".to_string());
    }
    unsafe extern "C" fn fake_class_create_instance(cls: ObjcClass, extra: usize) -> *mut c_void {
        record(format!(
            "class_createInstance(cls={:#x} extra={extra})",
            px(cls)
        ));
        let n = NEXT_INST.with(|c| {
            let v = c.get();
            c.set(v + 1);
            v
        });
        (0xD000usize + n * 16) as *mut c_void
    }
    unsafe extern "C" fn fake_class_create_instance_null(
        _cls: ObjcClass,
        _extra: usize,
    ) -> *mut c_void {
        record("class_createInstance(->null)".to_string());
        ptr::null_mut()
    }
    unsafe extern "C" fn fake_object_set_ivar(obj: *mut c_void, ivar: Ivar, value: *mut c_void) {
        record(format!(
            "object_setIvar(obj={:#x} ivar={:#x} value={:#x})",
            px(obj),
            px(ivar),
            px(value)
        ));
    }
    unsafe extern "C" fn fake_object_get_ivar(_obj: *mut c_void, _ivar: Ivar) -> *mut c_void {
        0x1234usize as *mut c_void
    }

    unsafe extern "C" fn dummy_forward(
        _s: *mut c_void,
        _c: *mut c_void,
        _i: *mut c_void,
    ) -> *mut c_void {
        ptr::null_mut()
    }
    unsafe extern "C" fn dummy_sig(
        _s: *mut c_void,
        _c: *mut c_void,
        _sel: *mut c_void,
    ) -> *mut c_void {
        ptr::null_mut()
    }
    unsafe extern "C" fn dummy_long(_s: *mut c_void, _c: *mut c_void, _a: *mut c_void) -> c_long {
        0
    }

    fn dummy_imps() -> ProxyImps {
        ProxyImps {
            forward_invocation: dummy_forward as *const () as *const c_void,
            method_signature: dummy_sig as *const () as *const c_void,
            conforms: dummy_long as *const () as *const c_void,
            is_kind_of_class: dummy_long as *const () as *const c_void,
        }
    }

    fn imps_in_order() -> [usize; 4] {
        let d = dummy_imps();
        [
            px(d.forward_invocation),
            px(d.method_signature),
            px(d.conforms),
            px(d.is_kind_of_class),
        ]
    }

    fn fake_runtime() -> ObjcRuntime {
        ObjcRuntime {
            sel_register_name: Some(fake_sel_register_name),
            objc_get_class: Some(fake_objc_get_class),
            allocate_class_pair: Some(fake_allocate_class_pair),
            class_add_ivar: Some(fake_class_add_ivar),
            class_add_method: Some(fake_class_add_method),
            register_class_pair: Some(fake_register_class_pair),
            class_create_instance: Some(fake_class_create_instance),
            object_set_ivar: Some(fake_object_set_ivar),
            object_get_ivar: Some(fake_object_get_ivar),
            class_get_instance_variable: Some(fake_class_get_instance_variable),
        }
    }

    // --- TlGuestProxy creation ----------------------------------------------

    #[test]
    fn ensure_class_creates_tl_guest_proxy_in_c_order() {
        reset_events();
        let rt = fake_runtime();
        let imps = dummy_imps();
        let mut state = ProxyClassState::default();
        let cls = tl_proxy_ensure_class_with(&rt, &imps, &mut state).unwrap();
        assert_eq!(px(cls), 0xB000);
        assert_eq!(px(state.class), 0xB000);
        assert_eq!(px(state.ivar), 0xC000);
        let ii = imps_in_order();
        assert_eq!(
            events(),
            vec![
                "objc_getClass(NSObject)".to_string(),
                "objc_allocateClassPair(super=0xa000 name=TlGuestProxy extra=0)".to_string(),
                "class_addIvar(name=tl_guest size=8 align=3 type=@)".to_string(),
                "class_getInstanceVariable(tl_guest)".to_string(),
                "sel_registerName(forwardInvocation:)".to_string(),
                format!(
                    "class_addMethod(sel=forwardInvocation: imp={:#x} types=v@:@)",
                    ii[0]
                ),
                "sel_registerName(methodSignatureForSelector:)".to_string(),
                format!(
                    "class_addMethod(sel=methodSignatureForSelector: imp={:#x} types=@@:@)",
                    ii[1]
                ),
                "sel_registerName(conformsToProtocol:)".to_string(),
                format!(
                    "class_addMethod(sel=conformsToProtocol: imp={:#x} types=B@:@)",
                    ii[2]
                ),
                "sel_registerName(isKindOfClass:)".to_string(),
                format!(
                    "class_addMethod(sel=isKindOfClass: imp={:#x} types=B@:@)",
                    ii[3]
                ),
                "objc_registerClassPair".to_string(),
            ]
        );
        // Second call: cached class, no further runtime traffic.
        reset_events();
        let again = tl_proxy_ensure_class_with(&rt, &imps, &mut state).unwrap();
        assert_eq!(px(again), 0xB000);
        assert!(events().is_empty());
    }

    #[test]
    fn ensure_class_without_ivar_resolver_still_registers() {
        reset_events();
        let mut rt = fake_runtime();
        rt.class_get_instance_variable = None;
        let mut state = ProxyClassState::default();
        let cls = tl_proxy_ensure_class_with(&rt, &dummy_imps(), &mut state).unwrap();
        assert!(!cls.is_null());
        assert!(state.ivar.is_null(), "C leaves tl_proxy_ivar null here");
        assert!(
            !events()
                .iter()
                .any(|e| e.contains("class_getInstanceVariable")),
            "no lookup event without the resolver"
        );
        assert_eq!(events().last().unwrap(), "objc_registerClassPair");
    }

    #[test]
    fn ensure_class_failures_leave_state_unpublished() {
        // Runtime not ready (e.g. failed dlopen): None, no calls.
        reset_events();
        let mut state = ProxyClassState::default();
        assert!(
            tl_proxy_ensure_class_with(&ObjcRuntime::default(), &dummy_imps(), &mut state)
                .is_none()
        );
        assert!(state.class.is_null());
        assert!(events().is_empty());

        // Allocation fails: None, nothing published, next call retries.
        reset_events();
        let mut rt = fake_runtime();
        rt.allocate_class_pair = Some(fake_allocate_class_pair_null);
        assert!(tl_proxy_ensure_class_with(&rt, &dummy_imps(), &mut state).is_none());
        assert!(state.class.is_null() && state.ivar.is_null());
        rt.allocate_class_pair = Some(fake_allocate_class_pair);
        assert!(tl_proxy_ensure_class_with(&rt, &dummy_imps(), &mut state).is_some());
    }

    // --- tl_proxy_for ---------------------------------------------------------

    fn preset_state(with_ivar: bool) -> ProxyClassState {
        ProxyClassState {
            class: 0xB000usize as *mut c_void,
            ivar: if with_ivar {
                0xC000usize as *mut c_void
            } else {
                ptr::null_mut()
            },
        }
    }

    #[test]
    fn proxy_for_caches_and_sets_guest_ivar() {
        reset_events();
        let rt = fake_runtime();
        let mut state = preset_state(true);
        let mut cache = ProxyCache::new();
        let p1 = tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x5000).unwrap();
        assert_eq!(px(p1), 0xD000);
        assert_eq!(
            events(),
            vec![
                "class_createInstance(cls=0xb000 extra=0)".to_string(),
                "object_setIvar(obj=0xd000 ivar=0xc000 value=0x5000)".to_string(),
            ]
        );
        // Cache hit: same proxy, no runtime traffic.
        clear_events();
        let p2 = tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x5000).unwrap();
        assert_eq!(p2, p1);
        assert!(events().is_empty());
        assert_eq!(cache.len(), 1);
        // Distinct guest: distinct proxy, cached separately.
        let p3 = tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x6000).unwrap();
        assert_ne!(p3, p1);
        assert_eq!(cache.lookup(0x5000), Some(p1));
        assert_eq!(cache.lookup(0x6000), Some(p3));
    }

    #[test]
    fn proxy_for_skips_setivar_without_handle_or_setter() {
        // No ivar handle: instance still created, cached, returned.
        reset_events();
        let rt = fake_runtime();
        let mut state = preset_state(false);
        let mut cache = ProxyCache::new();
        let p = tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x5000).unwrap();
        assert!(!p.is_null());
        assert!(!events().iter().any(|e| e.contains("object_setIvar")));
        assert_eq!(cache.lookup(0x5000), Some(p));

        // Handle but no setter (C: `tl_proxy_ivar && p_object_setIvar_fn`).
        reset_events();
        let mut rt = fake_runtime();
        rt.object_set_ivar = None;
        let mut state = preset_state(true);
        let mut cache = ProxyCache::new();
        let p = tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x5000).unwrap();
        assert!(!p.is_null());
        assert!(!events().iter().any(|e| e.contains("object_setIvar")));
    }

    #[test]
    fn proxy_for_create_failure_caches_nothing() {
        reset_events();
        let mut rt = fake_runtime();
        rt.class_create_instance = Some(fake_class_create_instance_null);
        let mut state = preset_state(true);
        let mut cache = ProxyCache::new();
        assert!(tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x5000).is_none());
        assert_eq!(cache.len(), 0);
        // Missing creator entirely: ensure still ran (class preset here),
        // then None — C's `!cls || !p_class_createInstance_fn` check.
        rt.class_create_instance = None;
        assert!(tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x5000).is_none());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn proxy_for_at_capacity_returns_uncached_proxy() {
        reset_events();
        let rt = fake_runtime();
        let mut state = preset_state(true);
        let mut cache = ProxyCache::with_capacity(1);
        let p1 = tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x5000).unwrap();
        // Full now: a different guest still gets a fresh proxy...
        let p2 = tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x6000).unwrap();
        assert_ne!(p2, p1);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.lookup(0x6000), None, "full-cache pair not stored");
        // ...and asking again allocates yet another (C behaviour).
        let p3 = tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x6000).unwrap();
        assert_ne!(p3, p2);
        assert_ne!(p3, p1);
        // The cached first entry still hits.
        assert_eq!(
            tl_proxy_for_with(&rt, &dummy_imps(), &mut state, &mut cache, 0x5000),
            Some(p1)
        );
    }

    #[test]
    fn proxy_guest_obj_round_trips_through_ivar() {
        let rt = fake_runtime();
        let state = preset_state(true);
        assert_eq!(
            tl_proxy_guest_obj_with(&rt, &state, 0xD000usize as *mut c_void),
            0x1234
        );
        let no_ivar = preset_state(false);
        assert_eq!(
            tl_proxy_guest_obj_with(&rt, &no_ivar, 0xD000usize as *mut c_void),
            0
        );
    }

    // --- guest_read_objc_str_with ---------------------------------------------

    struct StrMem {
        regions: Vec<(u64, u64)>,
        bytes: HashMap<u64, u8>,
        rd_calls: std::cell::RefCell<Vec<u64>>,
    }

    impl StrMem {
        fn in_regions(&self, a: u64, s: u64) -> bool {
            self.regions.iter().any(|(lo, hi)| a >= *lo && a + s <= *hi)
        }
        fn rd(&self, a: u64, _s: u64) -> u64 {
            self.rd_calls.borrow_mut().push(a);
            self.bytes.get(&a).copied().unwrap_or(0) as u64
        }
        fn put(&mut self, base: u64, data: &[u8]) {
            for (i, b) in data.iter().enumerate() {
                self.bytes.insert(base + i as u64, *b);
            }
        }
    }

    fn read_str(mem: &mut StrMem, ptr: u64, buf: &mut [u8]) -> bool {
        guest_read_objc_str_with(ptr, buf, |a, s| mem.in_regions(a, s), |a, s| mem.rd(a, s))
    }

    #[test]
    fn read_objc_str_matches_c_edges() {
        let base = 0x1_0000_0000u64;
        let mut mem = StrMem {
            regions: vec![(base, base + 0x1000)],
            bytes: HashMap::new(),
            rd_calls: Default::default(),
        };
        // Null and unmapped: false, buffer untouched.
        let mut buf = [0xEEu8; 16];
        assert!(!read_str(&mut mem, 0, &mut buf));
        assert!(!read_str(&mut mem, base + 0x9000, &mut buf));
        assert!(buf.iter().all(|&b| b == 0xEE));
        // Empty string: the NUL at i=0 is read, reports false (i == 0).
        mem.put(base, b"\0");
        assert!(!read_str(&mut mem, base, &mut buf));
        assert_eq!(buf[0], 0);
        // Non-printable first char: false, buffer untouched (early return).
        let mut buf = [0xEEu8; 16];
        mem.put(base, b"\x01A\0");
        assert!(!read_str(&mut mem, base, &mut buf));
        assert!(buf.iter().all(|&b| b == 0xEE));
        // High-bit first byte (negative C char): also rejected.
        mem.put(base, b"\x80A\0");
        assert!(!read_str(&mut mem, base, &mut buf));
        // Ordinary string.
        mem.put(base, b"Hello\0ignored");
        assert!(read_str(&mut mem, base, &mut buf));
        assert_eq!(&buf[..6], b"Hello\0");
        // Non-printable after one char: truncated success.
        mem.put(base, b"A\x7fB\0");
        assert!(read_str(&mut mem, base, &mut buf));
        assert_eq!(&buf[..2], b"A\0");
        // DEL (127) is > 126 as in C.
        mem.put(base, b"AB\x7f\0");
        assert!(read_str(&mut mem, base, &mut buf));
        assert_eq!(&buf[..3], b"AB\0");
    }

    #[test]
    fn read_objc_str_fills_buffer_minus_nul() {
        let base = 0x1_0000_0000u64;
        let mut mem = StrMem {
            regions: vec![(base, base + 0x1000)],
            bytes: HashMap::new(),
            rd_calls: Default::default(),
        };
        mem.put(base, &[b'x'; 200]);
        let mut buf = [0u8; 64];
        assert!(read_str(&mut mem, base, &mut buf));
        assert_eq!(buf[63], 0);
        assert!(buf[..63].iter().all(|&b| b == b'x'));
        assert_eq!(
            mem.rd_calls.borrow().len(),
            63,
            "C loop reads i+1 < bufsz bytes"
        );
        // Empty buffer: D4 guard (C would write buf[-1]).
        let mut empty: [u8; 0] = [];
        assert!(!read_str(&mut mem, base, &mut empty));
    }

    // --- guest_safe_rd64 (real, valid memory only) -----------------------------

    #[test]
    fn safe_rd64_reads_valid_aligned_and_unaligned() {
        let boxed = Box::new(0x1122_3344_5566_7788u64);
        let addr = &*boxed as *const u64 as u64;
        assert_eq!(guest_safe_rd64(addr), Some(0x1122_3344_5566_7788));
        // memcpy semantics: unaligned reads work (C copies 8 bytes).
        let bytes = [0xAAu8, 1, 2, 3, 4, 5, 6, 7, 8, 0xBB];
        let unaligned = bytes.as_ptr() as u64 + 1;
        assert_eq!(
            guest_safe_rd64(unaligned),
            Some(u64::from_le_bytes([1, 2, 3, 4, 5, 6, 7, 8]))
        );
    }

    // --- guest_obj_like_with ----------------------------------------------------

    struct FakeMem {
        regions: Vec<(u64, u64)>,
        /// addr → unreadable (None via missing) / word value.
        words: HashMap<u64, Option<u64>>,
        strs: HashMap<u64, bool>,
        region_calls: std::cell::RefCell<Vec<(u64, u64)>>,
        read_calls: std::cell::RefCell<Vec<u64>>,
        str_calls: std::cell::RefCell<Vec<u64>>,
    }

    impl FakeMem {
        fn new() -> Self {
            Self {
                regions: vec![(0x1_0000_0000, 0x1_0001_0000)],
                words: HashMap::new(),
                strs: HashMap::new(),
                region_calls: Default::default(),
                read_calls: Default::default(),
                str_calls: Default::default(),
            }
        }
        fn in_regions(&self, a: u64, s: u64) -> bool {
            self.region_calls.borrow_mut().push((a, s));
            self.regions.iter().any(|(lo, hi)| a >= *lo && a + s <= *hi)
        }
        fn safe_rd(&self, a: u64) -> Option<u64> {
            self.read_calls.borrow_mut().push(a);
            self.words.get(&a).copied().flatten()
        }
        fn read_str(&self, p: u64, buf: &mut [u8]) -> bool {
            self.str_calls.borrow_mut().push(p);
            let ok = self.strs.get(&p).copied().unwrap_or(false);
            if ok && !buf.is_empty() {
                buf[0] = b'X';
            }
            ok
        }
        fn obj_like(&self, v: u64) -> bool {
            guest_obj_like_with(
                v,
                |a, s| self.in_regions(a, s),
                |a| self.safe_rd(a),
                |p, b| self.read_str(p, b),
            )
        }
    }

    const OBJ: u64 = 0x1_0000_1000;
    const ISA: u64 = 0x1_0000_2000;

    #[test]
    fn obj_like_rejects_below_4gib_without_any_query() {
        let mem = FakeMem::new();
        assert!(!mem.obj_like(0));
        assert!(!mem.obj_like(0xFFFF_FFFF));
        assert!(mem.region_calls.borrow().is_empty());
        assert!(mem.read_calls.borrow().is_empty());
        // Constants match the C literals exactly.
        assert_eq!(OBJ_LIKE_MIN, 0x100000000u64);
        assert_eq!(HOST_ZONE_LO, 0x600000000000u64);
        assert_eq!(HOST_ZONE_HI, 0x800000000000u64);
    }

    #[test]
    fn obj_like_range_filter_regions_or_host_zone() {
        let mut mem = FakeMem::new();
        // >= 4 GiB but neither in regions nor in the host zone: no read.
        let v = 0x1_0001_0000; // just past the fake region
        assert!(!mem.obj_like(v));
        assert_eq!(*mem.region_calls.borrow(), vec![(v, 8)]);
        assert!(mem.read_calls.borrow().is_empty());
        // In the host zone (not in guest regions): proceeds to the read.
        let hz = HOST_ZONE_LO + 0x1234;
        mem.words.insert(hz, Some(ISA));
        assert!(mem.obj_like(hz));
        assert_eq!(*mem.read_calls.borrow(), vec![hz, hz + 32]);
        // Zone upper bound is exclusive, as in C (`v < 0x8000...`).
        let top = HOST_ZONE_HI;
        assert!(!mem.obj_like(top));
        assert!(!mem.read_calls.borrow().contains(&top));
    }

    #[test]
    fn obj_like_requires_readable_in_region_isa() {
        let mut mem = FakeMem::new();
        // Faulting isa read (missing word ⇒ None).
        assert!(!mem.obj_like(OBJ));
        assert_eq!(*mem.read_calls.borrow(), vec![OBJ]);
        // isa == 0.
        mem.words.insert(OBJ, Some(0));
        assert!(!mem.obj_like(OBJ));
        // isa outside regions (size-1 probe).
        mem.words.insert(OBJ, Some(0x1_0002_0000));
        assert!(!mem.obj_like(OBJ));
        assert!(mem.region_calls.borrow().contains(&(0x1_0002_0000, 1)));
        // No class-exclusion reads happen on any failure path above.
        assert!(!mem.read_calls.borrow().contains(&(OBJ + 32)));
    }

    #[test]
    fn obj_like_accepts_plain_guest_object() {
        let mut mem = FakeMem::new();
        mem.words.insert(OBJ, Some(ISA));
        assert!(mem.obj_like(OBJ));
        // Unreadable v+32 (no word): exclusion skipped, still object-like.
        assert_eq!(*mem.read_calls.borrow(), vec![OBJ, OBJ + 32]);
        assert!(mem.str_calls.borrow().is_empty());
        // Exact region-query sequence: (v,8) then (isa,1); the +32 read
        // faults so (ro,32) is never queried.
        assert_eq!(*mem.region_calls.borrow(), vec![(OBJ, 8), (ISA, 1)]);
    }

    #[test]
    fn obj_like_excludes_guest_class_structs() {
        const RO: u64 = 0x1_0000_3000;
        const NP: u64 = 0x1_0000_4000;
        let mut mem = FakeMem::new();
        mem.words.insert(OBJ, Some(ISA));
        mem.words.insert(OBJ + 32, Some(RO));
        mem.words.insert(RO + 24, Some(NP));
        // Readable printable name ⇒ this is a class, not an instance.
        mem.strs.insert(NP, true);
        assert!(!mem.obj_like(OBJ));
        assert_eq!(*mem.str_calls.borrow(), vec![NP]);
        assert!(mem.region_calls.borrow().contains(&(RO, 32)));
        assert!(mem.region_calls.borrow().contains(&(NP, 1)));
        // Same shape but the name does not read as a string ⇒ instance.
        mem.strs.insert(NP, false);
        assert!(mem.obj_like(OBJ));
    }

    #[test]
    fn obj_like_class_exclusion_guards_each_link() {
        const RO: u64 = 0x1_0000_3000;
        const NP: u64 = 0x1_0000_4000;
        // ro == 0.
        let mut mem = FakeMem::new();
        mem.words.insert(OBJ, Some(ISA));
        mem.words.insert(OBJ + 32, Some(0));
        assert!(mem.obj_like(OBJ));
        assert!(mem.str_calls.borrow().is_empty());
        // ro unreadable region (outside regions): no name read at ro+24.
        let mut mem = FakeMem::new();
        mem.words.insert(OBJ, Some(ISA));
        mem.words.insert(OBJ + 32, Some(0x1_0009_0000));
        assert!(mem.obj_like(OBJ));
        assert!(!mem.read_calls.borrow().contains(&(0x1_0009_0000 + 24)));
        // ro+24 read faults (missing word): np stays 0, no string probe.
        let mut mem = FakeMem::new();
        mem.words.insert(OBJ, Some(ISA));
        mem.words.insert(OBJ + 32, Some(RO));
        assert!(mem.obj_like(OBJ));
        assert!(mem.str_calls.borrow().is_empty());
        // np outside regions: no string probe.
        let mut mem = FakeMem::new();
        mem.words.insert(OBJ, Some(ISA));
        mem.words.insert(OBJ + 32, Some(RO));
        mem.words.insert(RO + 24, Some(0x1_0009_0000));
        mem.strs.insert(0x1_0009_0000, true);
        assert!(mem.obj_like(OBJ));
        assert!(mem.str_calls.borrow().is_empty());
        let _ = NP;
    }

    // --- substitution loops -------------------------------------------------------

    fn word_bytes(words: &[u64]) -> Vec<u8> {
        let mut v = Vec::new();
        for w in words {
            v.extend_from_slice(&w.to_le_bytes());
        }
        v
    }
    fn read_word(bytes: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
    }

    #[test]
    fn gp_substitution_skips_recv_and_sel() {
        let (g2, g4) = (0x5000u64, 0x6000u64);
        let mut gp = [0x1111u64, 0x2222, g2, 0x3333, g4, 0x4444];
        let seen_obj: std::cell::RefCell<Vec<u64>> = Default::default();
        let seen_proxy: std::cell::RefCell<Vec<u64>> = Default::default();
        substitute_proxies_in_gp_with(
            &mut gp,
            |v| {
                seen_obj.borrow_mut().push(v);
                v == 0x1111 || v == 0x2222 || v == g2 || v == g4
            },
            |v| {
                seen_proxy.borrow_mut().push(v);
                if v == g2 {
                    Some(0xD000usize as *mut c_void)
                } else {
                    None // g4: null proxy leaves the word untouched (C)
                }
            },
        );
        assert_eq!(gp, [0x1111, 0x2222, 0xD000, 0x3333, g4, 0x4444]);
        // gp[0]/gp[1] were never even classified.
        assert_eq!(*seen_obj.borrow(), vec![g2, 0x3333, g4, 0x4444]);
        assert_eq!(*seen_proxy.borrow(), vec![g2, g4]);
    }

    #[test]
    fn stack_substitution_full_words_only() {
        let (w0, w1, w2) = (0x5000u64, 0x6000u64, 0x7000u64);
        let mut stack = word_bytes(&[w0, w1, w2, 0xDEAD]);
        // nsb = 20: full words at 0 and 8 only (16+8 > 20). The w2
        // bytes at 16..20 are a partial word and must stay untouched
        // even though they prefix an object-like value.
        let tail_before = stack.clone();
        substitute_proxies_in_stackbytes_with(
            &mut stack,
            20,
            |v| v == w0 || v == w2,
            |v| {
                assert_eq!(v, w0, "proxy_for only for full object-like words");
                Some(0xD000usize as *mut c_void)
            },
        );
        assert_eq!(read_word(&stack, 0), 0xD000);
        assert_eq!(read_word(&stack, 8), w1);
        assert_eq!(&stack[16..], &tail_before[16..]);
        // nsb = 24: the w2 word now participates.
        let mut stack = word_bytes(&[w0, w1, w2, 0xDEAD]);
        substitute_proxies_in_stackbytes_with(
            &mut stack,
            24,
            |v| v == w2,
            |_v| Some(0xE000usize as *mut c_void),
        );
        assert_eq!(read_word(&stack, 16), 0xE000);
        assert_eq!(read_word(&stack, 24), 0xDEAD);
        // nsb = 0: nothing consulted.
        let mut stack = word_bytes(&[w0]);
        substitute_proxies_in_stackbytes_with(
            &mut stack,
            0,
            |v| {
                panic!("obj_like must not run for nsb=0 (saw {v:#x})");
            },
            |_v| unreachable!(),
        );
        assert_eq!(read_word(&stack, 0), w0);
    }

    #[test]
    fn combined_substitution_runs_gp_before_stack() {
        let mut gp = [0u64; 6];
        gp[2] = 0x5000;
        let mut stack = word_bytes(&[0x6000, 0x7000]);
        let order: std::cell::RefCell<Vec<u64>> = Default::default();
        substitute_proxies_with(
            &mut gp,
            &mut stack,
            16,
            |_v| true,
            |v| {
                order.borrow_mut().push(v);
                Some(0xD000usize as *mut c_void)
            },
        );
        // GP words 2..6 first (0x5000, 0, 0, 0), then stack words.
        assert_eq!(*order.borrow(), vec![0x5000, 0, 0, 0, 0x6000, 0x7000]);
        assert_eq!(gp[2], 0xD000);
        assert_eq!(read_word(&stack, 0), 0xD000);
    }
}
