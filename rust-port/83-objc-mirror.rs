//! Slice 83 — ObjC mirror classes: host subclasses for guest classes
//! whose superclass chain reaches a host class, plus the instance
//! allocation decision (mirror object vs plain guest allocation).
//!
//! C sources ported:
//! - `src/hostcall.c:549-663` — the mirror-class block proper:
//!   `TlMirrorEnt` + `tl_mirrors[1024]`/`tl_nmirrors` registry
//!   (:550-551), `tl_guest_klass_of_class` (:553-556),
//!   `tl_mirror_class_imp` (:557-561), `tl_mirror_superclass_imp`
//!   (:562-572), `tl_mirror_guest_super` (:573-582),
//!   `tl_mirror_class_for` (:583-645) and `guest_alloc_instance`
//!   (:646-663).
//! - `src/hostcall.c:384-390` — `guest_read_objc_str`, ported locally:
//!   the mirror naming path reads the guest class name through it.
//! - `src/hostcall.c:665-706` — the corrected-size chain the mirror
//!   sizing depends on: `tl_guest_ro_instance_size` (:666-670),
//!   `tl_guest_min_ivar_offset` (:671-688), `tl_layout_delta`
//!   (:689-703), `tl_corrected_size` (:704-706; forward-declared at
//!   :546). Ported locally so this slice is self-contained; if the
//!   ivar-layout slice owns these at integration, drop the duplicates
//!   (TODO 4).
//! - `src/hostcall.c:232-277` — the `p_*` libobjc fn-pointer typedefs
//!   (`tl_selreg_fn` … `tl_getsuper_fn`), mirrored as local type
//!   aliases; `tl_host_instance_size` (:278-280) is referenced through
//!   the runtime trait; `objc_rt_init` (:287-313) is referenced only.
//! - `src/hostcall.c:510-518` — proxy IMP declarations
//!   (`tl_proxy_forwardInvocation`, `tl_proxy_methodSignature`,
//!   `tl_proxy_conforms`, `tl_proxy_isKindOfClass`); defined in the
//!   proxy slice, declared here as extern stubs (TODO 2).
//! - `src/hostcall.c:547` — `extern void tl_imp_trampoline(void);`
//!   (assembly/native IMP for all guest methods); extern stub.
//! - `src/hostcall.c:548` — `guest_collect_methods` declaration
//!   (definition :904-955, category/method-list slice); extern stub
//!   with a `Vec` conversion seam in `collect_methods_c` (TODO 3).
//! - `src/tl.h:53-54` (`in_regions`, `rd_mem`), `:84`
//!   (`tl_mirror_guest_super` signature, exported `#[no_mangle]`
//!   below), `:85` (`tl_host_instance_size`).
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - Registry is a linear-scan table capped at 1024. Lookup by guest
//!   class happens before any runtime init, so a cached mirror is
//!   returned even if the ObjC runtime is unavailable. A class is
//!   stored only after `objc_registerClassPair`, and only when a slot
//!   is free; at capacity the class is still created and returned but
//!   not stored, so a repeat call re-attempts creation (:642).
//! - Superclass resolution (`tl_mirror_class_for`): a guest superclass
//!   (`in_regions(sup, 8)`) recurses into the mirror registry and is
//!   sized with `tl_corrected_size(sup)`; a host superclass is used
//!   as-is and sized with `tl_host_instance_size(sup)`; no superclass
//!   falls back to `objc_getClass("NSObject")` with size 8. A null
//!   superclass result (host branch or failed recursion) aborts with
//!   null — in the recursion branch only *after* the corrected size
//!   was computed, exactly as in C.
//! - Naming: the guest name is reused verbatim only when non-empty
//!   *and* no host class of that name exists (short-circuit: an empty
//!   name never queries `objc_getClass`); otherwise the mirror is
//!   `"<name|Guest>TlM<hex guest-class-addr>"`, truncated to the C
//!   `mname[300]` buffer (299 chars).
//! - Sizing: `objc_allocateClassPair` always gets `extraBytes = 0`.
//!   Modern libobjc ignores `extraBytes` for instanceSize (verified
//!   empirically in C: usable size stayed 16 with extra=333), so the
//!   guest ivar space is reserved with one dummy ivar `"tl_space"`,
//!   size `want_sz - super_sz`, alignment 3, type `"@"`, only when
//!   the corrected guest size exceeds the superclass size.
//! - Registration order: dummy ivar, then the five special IMPs
//!   (`forwardInvocation:` `v@:@`, `methodSignatureForSelector:`
//!   `@@:@`, `conformsToProtocol:` `B@:@`, `isKindOfClass:` `B@:@`,
//!   `superclass` `@@:` — the last being this slice's own
//!   `tl_mirror_superclass_imp`), then one trampoline IMP per
//!   collected guest method on both sides (instance methods on the
//!   mirror class, class methods on its metaclass; a null metaclass
//!   silently skips the class side), skipping the same five
//!   selectors on both sides. Both sides are collected before the
//!   metaclass is looked up, all methods are added before
//!   `objc_registerClassPair`, and the registry insert and the
//!   `TL_TRACE_DL` line come after registration. `class_addMethod` /
//!   `class_addIvar` return values are ignored, as in C.
//! - `tl_mirror_guest_super`: walks at most 64 superclass hops and
//!   returns the first superclass that is not in guest regions (the
//!   first host superclass), 0 on a null superclass or hop
//!   exhaustion.
//! - `guest_alloc_instance`: mirror allocation (`class_createInstance`
//!   with extraBytes 0) only when the chain reaches a host superclass;
//!   any failure (no chain, no mirror, null instance) falls through
//!   to a plain `calloc(1, max(instanceSize, 8))` guest object with
//!   the guest class pointer stored as `isa`, returning 0 when
//!   `calloc` fails. Mirrors the C fallback at :657-662 exactly.
//! - Guest-memory reads use wrapping address arithmetic (`gklass+32`
//!   etc.) and corrected-size addition wraps in `u32`, as C does.
//!
//! Deviations (each also marked `DEVIATION:` where it happens):
//! - D1 locking: C's `tl_mirrors` is unsynchronized. The global
//!   wrappers here hold a `Mutex` (poison-recovering) across creation;
//!   recursion goes through the inner `&mut MirrorRegistry`, which
//!   never re-locks. See TODO 5.
//! - D2 `CString::new(..).unwrap_or_default()` for names/selectors
//!   (interior NUL becomes ""). Unreachable for inputs the C code
//!   produces (guest names are printable-ASCII buffers, selectors
//!   and types are C strings from `guest_collect_methods`).
//! - D3 the collected-method count is clamped to the 1024-entry
//!   buffer in `collect_methods_c`; C trusts the collector's count.
//! - D4 libobjc entry points are linked directly (extern decls
//!   below) instead of C's `dlopen` + `p_*` table; `rt_ready` folds
//!   in C's `p_allocateClassPair_fn` non-null check. See TODO 1.
//!
//! Integration TODOs:
//! 1. Runtime resolution: merge with the `objc_rt_init` slice
//!    (`hostcall.c:287-313`). Either link libobjc and delete the C
//!    `p_*` globals, or route `LibObjcRuntime` through that table.
//!    Until then, symbols whose absence C mapped to a null `p_*`
//!    (some then called unchecked, e.g. `p_objc_getClass_fn` at
//!    :596/:604) become dyld link failures instead. The one guard C
//!    does check in this block — `p_class_createInstance_fn` in
//!    `guest_alloc_instance` (:652) — is preserved as "runtime
//!    returns null" in the trait.
//! 2. IMP stubs: `tl_proxy_*` are `static` in C (`hostcall.c:514-517`,
//!    defined :781-898) and `tl_imp_trampoline` is an asm stub
//!    (`:547`, handler :991+). The proxy/trampoline slices must
//!    export these symbols (drop `static`) or register their
//!    addresses through the runtime table at integration.
//!    `tl_mirror_superclass_imp` is defined in this slice.
//! 3. `guest_collect_methods` is `static` in C (:548 decl, :904
//!    definition, needs the guest-category registry). Export it or
//!    keep the `collect_methods_c` conversion seam — the core takes
//!    a `Vec<CollectedMethod>` collector closure either way.
//! 4. Corrected-size helpers (:665-706) are ported locally; merge
//!    with the ivar-layout slice if it owns them (C forward-declares
//!    `tl_corrected_size` at :546 for this same reason).
//! 5. Lock audit (D1): the global lock is held across mirror
//!    creation, including `objc_registerClassPair` and
//!    `class_createInstance`. C is lock-free and re-entrant there; a
//!    libobjc callback into `tl_mirror_superclass_imp` during
//!    creation would deadlock here. Audit at integration; likely
//!    safe (superclass IMP fires on message sends, not registration),
//!    but the C assumption (single interpreter thread creates
//!    mirrors) should be stated where the lock is introduced.
//! 6. `tl_mirror_class_imp` (:557-561) is defined in C but *never
//!    registered* (no other reference in the tree). Preserved here as
//!    a helper + global IMP; decide at integration whether the
//!    `"class"` selector should be registered on mirrors (note the
//!    trampoline loop does not skip `"class"`, so a guest `class`
//!    method would get the trampoline instead).
//! 7. Registry-full repeat calls (above) re-attempt
//!    `objc_allocateClassPair` with the same name; libobjc will
//!    likely fail the duplicate and return null. Preserved from C.
//! 8. Recursion depth: `mirror_class_for` superclass recursion is
//!    unbounded in C (cyclic guest chain = stack overflow) and here;
//!    the 64-hop cap in `tl_mirror_guest_super` and the depth-32 cap
//!    in `tl_layout_delta` are C's own inconsistent caps, preserved.
//!    Hardening is a separate slice.
//! 9. Trace line: C re-`dlopen`s libobjc on every trace for
//!    `object_getClassName` (:643). Here it is a direct extern via
//!    the runtime trait; the printed text is preserved, including
//!    `(null)` for a null superclass-name result (Darwin `%s` of
//!    NULL). When the C `dlsym` fails, C prints `""` instead —
//!    trace-only difference.

use std::ffi::{c_char, c_int, c_long, c_void, CString, CStr};
use std::ptr;
use std::sync::{Mutex, MutexGuard};

// ---------------------------------------------------------------------------
// Constants (offsets/sizes from the C mirror block)
// ---------------------------------------------------------------------------

/// `hostcall.c:551` `tl_mirrors[1024]` capacity.
pub const MAX_MIRRORS: usize = 1024;
/// `hostcall.c:622` per-side collector buffer (`calloc(1024, ...)`).
pub const MAX_COLLECTED_METHODS: usize = 1024;
/// `hostcall.c:575` superclass-walk hop cap in `tl_mirror_guest_super`.
pub const MIRROR_GUEST_SUPER_MAX_HOPS: i32 = 64;
/// `hostcall.c:690` recursion cap in `tl_layout_delta` (`depth > 32`).
pub const LAYOUT_DELTA_MAX_DEPTH: i32 = 32;
/// `hostcall.c:601` `char nmbuf[256]`.
pub const GUEST_NAME_BUF_SIZE: usize = 256;
/// `hostcall.c:603` `char mname[300]` (299 usable chars + NUL).
pub const MIRROR_NAME_BUF_SIZE: usize = 300;
/// Guest class struct offsets: superclass at +8 (`rd_mem(k+8, 8)`
/// throughout), metaclass/`isa` at +0 (class-side start node,
/// :625), `class_ro_t*` at +32 (:586).
pub const CLASS_METACLASS_OFFSET: u64 = 0;
pub const CLASS_SUPERCLASS_OFFSET: u64 = 8;
pub const CLASS_RO_OFFSET: u64 = 32;
/// `class_ro_t` offsets: instance size `uint32_t` at +8 (:666-670),
/// name pointer at +24 (:602), ivar list at +48 (:674).
pub const RO_INSTANCE_SIZE_OFFSET: u64 = 8;
pub const RO_NAME_OFFSET: u64 = 24;
pub const RO_IVARS_OFFSET: u64 = 48;
/// Dummy ivar reserving guest ivar space (:613): name `"tl_space"`,
/// alignment argument 3, type `"@"`.
pub const DUMMY_IVAR_NAME: &str = "tl_space";
pub const DUMMY_IVAR_ALIGNMENT: u8 = 3;
pub const DUMMY_IVAR_TYPE: &str = "@";
/// `tl_guest_min_ivar_offset`'s "no ivars" sentinel (`0xFFFFFFFFu`).
pub const NO_IVAR_OFFSET: u32 = u32::MAX;
/// Selectors that never receive the trampoline IMP (:621), because
/// the mirror installs special IMPs for them on the instance side.
pub const SKIP_SELECTORS: [&str; 5] = [
    "forwardInvocation:",
    "methodSignatureForSelector:",
    "conformsToProtocol:",
    "isKindOfClass:",
    "superclass",
];

// ---------------------------------------------------------------------------
// Types: registry entry and the C fn-pointer typedefs (hostcall.c:232-277)
// ---------------------------------------------------------------------------

/// `hostcall.c:550` `typedef struct { uint64_t gklass; void *mclass; }`.
/// Field `gklass` renamed `guest_class`. Only compared/copied here;
/// stored values come from `objc_allocateClassPair` success paths.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TlMirrorEnt {
    pub guest_class: u64,
    pub mirror_class: *mut c_void,
}

/// C `void *` opaque ObjC objects (`SEL`, `Class`, `IMP` are all
/// pointer-sized opaquely; the C typedefs differ only in signature).
pub type Sel = c_void;
pub type Imp = c_void;

// libobjc function-pointer typedefs, mirroring hostcall.c:233-277.
// The runtime trait below bundles the ones this slice calls; the
// remaining aliases document the C table for the runtime slice.
pub type SelRegisterNameFn = unsafe extern "C" fn(*const c_char) -> *mut Sel;
pub type ObjcGetClassFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
pub type ObjectGetClassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
pub type ClassAddMethodFn =
    unsafe extern "C" fn(*mut c_void, *mut Sel, *mut Imp, *const c_char) -> c_int;
pub type ClassAddIvarFn =
    unsafe extern "C" fn(*mut c_void, *const c_char, usize, u8, *const c_char) -> c_int;
pub type AllocateClassPairFn =
    unsafe extern "C" fn(*mut c_void, *const c_char, usize) -> *mut c_void;
pub type RegisterClassPairFn = unsafe extern "C" fn(*mut c_void);
pub type ClassCreateInstanceFn = unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void;
pub type ClassGetInstanceSizeFn = unsafe extern "C" fn(*mut c_void) -> usize;
pub type ClassIsMetaClassFn = unsafe extern "C" fn(*mut c_void) -> u8;
pub type ClassGetSuperclassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates; see TODO 1-3)
// ---------------------------------------------------------------------------

extern "C" {
    // Guest memory (memory.c via tl.h:53-54).
    fn rd_mem(addr: u64, size: c_int) -> u64;
    fn in_regions(addr: u64, size: u64) -> bool;

    // ObjC runtime init + host instance size (hostcall.c:278,287;
    // both `static`/file-local in C except `tl_host_instance_size`).
    fn objc_rt_init() -> c_int;
    fn tl_host_instance_size(hostcls: u64) -> u32;

    // libobjc entry points C resolves into `p_*` globals via
    // `objc_rt_init`'s dlopen/dlsym (hostcall.c:290-310). DEVIATION D4.
    fn sel_registerName(name: *const c_char) -> *mut Sel;
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn object_getClass(obj: *mut c_void) -> *mut c_void;
    fn object_getClassName(cls: *mut c_void) -> *const c_char;
    fn class_addMethod(
        cls: *mut c_void,
        sel: *mut Sel,
        imp: *mut Imp,
        types: *const c_char,
    ) -> c_int;
    fn class_addIvar(
        cls: *mut c_void,
        name: *const c_char,
        size: usize,
        alignment: u8,
        typ: *const c_char,
    ) -> c_int;
    fn objc_allocateClassPair(
        superclass: *mut c_void,
        name: *const c_char,
        extra_bytes: usize,
    ) -> *mut c_void;
    fn objc_registerClassPair(cls: *mut c_void);
    fn class_createInstance(cls: *mut c_void, extra_bytes: usize) -> *mut c_void;

    // Guest method collection (static in C, hostcall.c:548/904).
    fn guest_collect_methods(
        start_node: u64,
        kc_class: u64,
        class_method: c_int,
        out_sels: *mut *mut c_char,
        out_types: *mut *mut c_char,
        maxout: c_int,
    ) -> c_int;

    // Forwarding/trampoline IMPs (TODO 2): proxy IMPs are static in
    // C (hostcall.c:514-517, defs :781-898); the trampoline is an
    // asm/native stub (hostcall.c:547, handler :991+).
    fn tl_proxy_forwardInvocation(
        self_: *mut c_void,
        cmd: *mut c_void,
        inv: *mut c_void,
    ) -> *mut c_void;
    fn tl_proxy_methodSignature(
        self_: *mut c_void,
        cmd: *mut c_void,
        sel: *mut c_void,
    ) -> *mut c_void;
    fn tl_proxy_conforms(
        self_: *mut c_void,
        cmd: *mut c_void,
        proto: *mut c_void,
    ) -> c_long;
    fn tl_proxy_isKindOfClass(
        self_: *mut c_void,
        cmd: *mut c_void,
        cls: *mut c_void,
    ) -> c_long;
    fn tl_imp_trampoline();

    // libc.
    fn calloc(count: usize, size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
    fn getenv(name: *const c_char) -> *mut c_char;
}

// ---------------------------------------------------------------------------
// Seams: guest memory and the ObjC runtime
// ---------------------------------------------------------------------------

/// Guest-memory access `tl_mirror_class_for` and friends need:
/// `rd_mem`/`in_regions` (tl.h:53-54). `CMemory` is the real C impl;
/// tests substitute a byte-map fake.
pub trait GuestMemory {
    fn rd_mem(&self, addr: u64, size: c_int) -> u64;
    fn in_regions(&self, addr: u64, size: u64) -> bool;
}

/// Real guest memory: forwards to the C `rd_mem`/`in_regions`.
pub struct CMemory;

impl GuestMemory for CMemory {
    fn rd_mem(&self, addr: u64, size: c_int) -> u64 {
        // SAFETY: plain integer arguments, exactly as the C call sites.
        unsafe { rd_mem(addr, size) }
    }
    fn in_regions(&self, addr: u64, size: u64) -> bool {
        // SAFETY: plain integer arguments, exactly as the C call sites.
        unsafe { in_regions(addr, size) }
    }
}

/// The libobjc operations mirror creation calls, one method per C
/// `p_*` call site. IMP getters exist so tests can name the special
/// IMPs without linking the proxy/trampoline slices (TODO 2);
/// `LibObjcRuntime` returns the real extern addresses.
pub trait ObjcRuntime {
    /// C: `objc_rt_init() && p_allocateClassPair_fn` (:585).
    fn rt_ready(&self) -> bool;
    /// C: `p_objc_getClass_fn(name)`.
    fn objc_get_class(&self, name: *const c_char) -> *mut c_void;
    /// C: `p_allocateClassPair_fn(super, name, extra)`.
    fn allocate_class_pair(
        &self,
        superclass: *mut c_void,
        name: *const c_char,
        extra_bytes: usize,
    ) -> *mut c_void;
    /// C: `p_class_addIvar_fn(cls, name, size, align, type)`.
    fn add_ivar(
        &self,
        cls: *mut c_void,
        name: *const c_char,
        size: usize,
        alignment: u8,
        typ: *const c_char,
    ) -> c_int;
    /// C: `p_class_addMethod_fn(cls, p_sel_registerName_fn(sel_name), imp, types)`.
    fn add_method(
        &self,
        cls: *mut c_void,
        sel_name: *const c_char,
        imp: *mut Imp,
        types: *const c_char,
    ) -> c_int;
    /// C: `p_registerClassPair_fn(cls)`.
    fn register_class_pair(&self, cls: *mut c_void);
    /// C: `p_object_getClass_fn(obj)`.
    fn object_get_class(&self, obj: *mut c_void) -> *mut c_void;
    /// C trace only: `object_getClassName(super)` via a fresh dlsym (:643).
    fn object_get_class_name(&self, cls: *mut c_void) -> *const c_char;
    /// C: `p_class_createInstance_fn(cls, extra)`; a missing C fn
    /// pointer (:652) is modelled as returning null.
    fn create_instance(&self, cls: *mut c_void, extra_bytes: usize) -> *mut c_void;
    /// C: `tl_host_instance_size(hostcls)` (:278-280).
    fn host_instance_size(&self, hostcls: u64) -> u32;

    fn forward_invocation_imp(&self) -> *mut Imp;
    fn method_signature_imp(&self) -> *mut Imp;
    fn conforms_imp(&self) -> *mut Imp;
    fn is_kind_of_class_imp(&self) -> *mut Imp;
    fn trampoline_imp(&self) -> *mut Imp;
}

/// Real runtime: direct libobjc externs (DEVIATION D4 / TODO 1).
pub struct LibObjcRuntime;

impl ObjcRuntime for LibObjcRuntime {
    fn rt_ready(&self) -> bool {
        // SAFETY: no arguments; C's init is idempotent (tried/ready flags).
        unsafe { objc_rt_init() != 0 }
    }

    fn objc_get_class(&self, name: *const c_char) -> *mut c_void {
        // SAFETY: `name` is a caller-provided NUL-terminated string.
        unsafe { objc_getClass(name) }
    }

    fn allocate_class_pair(
        &self,
        superclass: *mut c_void,
        name: *const c_char,
        extra_bytes: usize,
    ) -> *mut c_void {
        // SAFETY: NUL-terminated name; superclass is a live Class.
        unsafe { objc_allocateClassPair(superclass, name, extra_bytes) }
    }

    fn add_ivar(
        &self,
        cls: *mut c_void,
        name: *const c_char,
        size: usize,
        alignment: u8,
        typ: *const c_char,
    ) -> c_int {
        // SAFETY: NUL-terminated strings; sizes are plain values.
        unsafe { class_addIvar(cls, name, size, alignment, typ) }
    }

    fn add_method(
        &self,
        cls: *mut c_void,
        sel_name: *const c_char,
        imp: *mut Imp,
        types: *const c_char,
    ) -> c_int {
        // SAFETY: registered selector + IMP/types are caller-owned
        // NUL-terminated strings living for the call, as in C.
        unsafe {
            let sel = sel_registerName(sel_name);
            class_addMethod(cls, sel, imp, types)
        }
    }

    fn register_class_pair(&self, cls: *mut c_void) {
        // SAFETY: `cls` was just allocated and populated by the caller.
        unsafe { objc_registerClassPair(cls) }
    }

    fn object_get_class(&self, obj: *mut c_void) -> *mut c_void {
        // SAFETY: libobjc tolerates any pointer (null gives null).
        unsafe { object_getClass(obj) }
    }

    fn object_get_class_name(&self, cls: *mut c_void) -> *const c_char {
        // SAFETY: libobjc returns a static string or null.
        unsafe { object_getClassName(cls) }
    }

    fn create_instance(&self, cls: *mut c_void, extra_bytes: usize) -> *mut c_void {
        // SAFETY: `cls` is a registered mirror class.
        unsafe { class_createInstance(cls, extra_bytes) }
    }

    fn host_instance_size(&self, hostcls: u64) -> u32 {
        // SAFETY: the C helper is non-static (tl.h:85) and null-safe.
        unsafe { tl_host_instance_size(hostcls) }
    }

    fn forward_invocation_imp(&self) -> *mut Imp {
        tl_proxy_forwardInvocation as *mut Imp
    }
    fn method_signature_imp(&self) -> *mut Imp {
        tl_proxy_methodSignature as *mut Imp
    }
    fn conforms_imp(&self) -> *mut Imp {
        tl_proxy_conforms as *mut Imp
    }
    fn is_kind_of_class_imp(&self) -> *mut Imp {
        tl_proxy_isKindOfClass as *mut Imp
    }
    fn trampoline_imp(&self) -> *mut Imp {
        tl_imp_trampoline as *mut Imp
    }
}

/// One collected guest method: `(selector, type encoding)` pair, the
/// Rust form of `guest_collect_methods`' parallel `char **` outputs
/// (:548). Strings are owned copies (the C collector `strdup`s).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectedMethod {
    pub selector: String,
    pub types: String,
}

/// Collector seam: `(start_node, kc_class, class_method) -> methods`,
/// matching `guest_collect_methods`' first three parameters and side
/// convention (0 = instance methods from the class node, 1 = class
/// methods from the metaclass node).
pub type MethodCollector<'a> = &'a dyn Fn(u64, u64, bool) -> Vec<CollectedMethod>;

// ---------------------------------------------------------------------------
// Small ported helpers: guest class fields, name reading, C formatting
// ---------------------------------------------------------------------------

fn guest_superclass(mem: &dyn GuestMemory, klass: u64) -> u64 {
    mem.rd_mem(klass.wrapping_add(CLASS_SUPERCLASS_OFFSET), 8)
}

fn guest_class_ro(mem: &dyn GuestMemory, klass: u64) -> u64 {
    mem.rd_mem(klass.wrapping_add(CLASS_RO_OFFSET), 8)
}

/// Port of `guest_read_objc_str` (`hostcall.c:384-390`): copies a
/// printable-ASCII (32..=126) NUL-terminated string out of guest
/// memory into `buf`, returning `i > 0` (non-empty). Preserved edge
/// semantics: an invalid pointer or a non-printable first byte
/// returns false *without touching `buf`* (callers pre-zero it); a
/// non-printable later byte truncates there; a string filling the
/// buffer loses its last byte to the forced terminator. The size-0
/// buffer the C would mishandle (`bufsz - 1` underflow) returns
/// false here (DEVIATION: guard for an unreachable-in-C case).
pub fn guest_read_objc_str(mem: &dyn GuestMemory, ptr: u64, buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return false;
    }
    if ptr == 0 || !mem.in_regions(ptr, 1) {
        return false;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let c = mem.rd_mem(ptr.wrapping_add(i as u64), 1) as u8;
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

/// `String` view of a fixed C buffer up to the first NUL.
fn bytes_to_c_string(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// DEVIATION D2: `CString::new` failure (interior NUL) yields "".
fn c_string(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

/// C `printf("%#llx", v)`: lowercase hex with `0x` prefix, plain `0`
/// for zero (the `#` flag adds the prefix only for non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// C `printf("%p", p)` rendering on Darwin: `0x…`, `0x0` for null.
fn c_ptr(p: *const c_void) -> String {
    format!("{:#x}", p as usize)
}

/// `getenv("TL_TRACE_DL") != NULL` (:643). Note C truthiness: any
/// set value counts, including the empty string.
fn tl_trace_dl_enabled() -> bool {
    // SAFETY: static NUL-terminated literal; result is only tested
    // for null, never freed or written through.
    unsafe { !getenv(b"TL_TRACE_DL\0".as_ptr() as *const c_char).is_null() }
}

/// Truncate to the C `mname[300]` capacity (299 chars + NUL), as
/// `snprintf` would (:603-605).
fn truncate_mirror_name(mut s: String) -> String {
    let max = MIRROR_NAME_BUF_SIZE - 1;
    if s.len() > max {
        let mut bytes = std::mem::take(&mut s).into_bytes();
        bytes.truncate(max);
        // Names here are printable ASCII + hex suffix, so this is
        // exact; lossy conversion only guards a hypothetical split.
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        s
    }
}

/// Mirror-name decision (:604-605): reuse the guest name only when
/// non-empty and no host class of that name exists; otherwise
/// `"<name|Guest>TlM<hex gklass>"`. An empty name does not query
/// `objc_getClass`, matching the C short-circuit.
fn mirror_class_name(rt: &dyn ObjcRuntime, guest_name: &str, gklass: u64) -> String {
    let raw = if !guest_name.is_empty() {
        let name_c = c_string(guest_name);
        if rt.objc_get_class(name_c.as_ptr()).is_null() {
            guest_name.to_string()
        } else {
            format!("{guest_name}TlM{gklass:x}")
        }
    } else {
        format!("GuestTlM{gklass:x}")
    };
    truncate_mirror_name(raw)
}

// ---------------------------------------------------------------------------
// Corrected instance size (hostcall.c:666-706, ported locally; TODO 4)
// ---------------------------------------------------------------------------

/// `tl_guest_ro_instance_size` (:666-670): the guest `class_ro_t`
/// instance size, or 0 when the ro pointer is invalid.
pub fn tl_guest_ro_instance_size(mem: &dyn GuestMemory, klass: u64) -> u32 {
    let ro = guest_class_ro(mem, klass);
    if ro == 0 || !mem.in_regions(ro, 32) {
        return 0;
    }
    mem.rd_mem(ro.wrapping_add(RO_INSTANCE_SIZE_OFFSET), 4) as u32
}

/// `tl_guest_min_ivar_offset` (:671-688): smallest non-negative ivar
/// offset declared by `klass`, or `NO_IVAR_OFFSET` when the ivar
/// list is missing/malformed (or declares no usable entry).
pub fn tl_guest_min_ivar_offset(mem: &dyn GuestMemory, klass: u64) -> u32 {
    let ro = guest_class_ro(mem, klass);
    if ro == 0 || !mem.in_regions(ro, 64) {
        return NO_IVAR_OFFSET;
    }
    let ivars = mem.rd_mem(ro.wrapping_add(RO_IVARS_OFFSET), 8);
    if ivars == 0 || !mem.in_regions(ivars, 8) {
        return NO_IVAR_OFFSET;
    }
    let entsize = mem.rd_mem(ivars, 4) as u32;
    let cnt = mem.rd_mem(ivars.wrapping_add(4), 4) as u32;
    if entsize == 0 || entsize < 24 || cnt > 4096 {
        return NO_IVAR_OFFSET;
    }
    let mut mn = NO_IVAR_OFFSET;
    for i in 0..cnt {
        let e = ivars
            .wrapping_add(8)
            .wrapping_add((i as u64).wrapping_mul(entsize as u64));
        if !mem.in_regions(e, 24) {
            break;
        }
        let slotp = mem.rd_mem(e, 8);
        if slotp == 0 || !mem.in_regions(slotp, 4) {
            continue;
        }
        // C: `(int64_t)(int32_t)rd_mem(slotp, 4)` — truncate to
        // i32, then sign-extend.
        let off = (mem.rd_mem(slotp, 4) as u32 as i32) as i64;
        if off >= 0 && (off as u32) < mn {
            mn = off as u32;
        }
    }
    mn
}

/// `tl_layout_delta` (:689-703): how far the corrected superclass
/// size diverges from the superclass size the guest ivar offsets
/// were compiled against. Depth-capped at 32 exactly as in C.
pub fn tl_layout_delta(
    mem: &dyn GuestMemory,
    rt: &dyn ObjcRuntime,
    klass: u64,
    depth: i32,
) -> i64 {
    if depth > LAYOUT_DELTA_MAX_DEPTH || klass == 0 {
        return 0;
    }
    let sup = guest_superclass(mem, klass);
    let mut assumed = tl_guest_min_ivar_offset(mem, klass);
    let super_corrected = if sup != 0 && mem.in_regions(sup, 8) {
        let gsup = tl_guest_ro_instance_size(mem, sup);
        let corrected = gsup as i64 + tl_layout_delta(mem, rt, sup, depth + 1);
        if assumed == NO_IVAR_OFFSET {
            assumed = gsup;
        }
        corrected
    } else {
        let corrected = if sup != 0 {
            rt.host_instance_size(sup) as i64
        } else {
            8
        };
        if assumed == NO_IVAR_OFFSET {
            assumed = 8;
        }
        corrected
    };
    super_corrected - assumed as i64
}

/// `tl_corrected_size` (:704-706) over explicit seams: guest ro size
/// plus the (wrapping, `u32`-cast) layout delta.
pub fn tl_corrected_size_with(mem: &dyn GuestMemory, rt: &dyn ObjcRuntime, klass: u64) -> u32 {
    tl_guest_ro_instance_size(mem, klass)
        .wrapping_add(tl_layout_delta(mem, rt, klass, 0) as u32)
}

/// `tl_corrected_size` against the real C memory/runtime.
pub fn tl_corrected_size(klass: u64) -> u32 {
    tl_corrected_size_with(&CMemory, &LibObjcRuntime, klass)
}

// ---------------------------------------------------------------------------
// The mirror registry (hostcall.c:550-551, 553-572, 583-645)
// ---------------------------------------------------------------------------

/// `tl_mirrors` + `tl_nmirrors` (:550-551) as a `Vec`-backed table
/// with the C capacity. Linear scans preserve the C lookup order
/// (first match wins; duplicates cannot be inserted by the creation
/// path because the cache is checked first).
#[derive(Clone, Debug)]
pub struct MirrorRegistry {
    entries: Vec<TlMirrorEnt>,
    capacity: usize,
}
unsafe impl Send for TlMirrorEnt {}
unsafe impl Sync for TlMirrorEnt {}
unsafe impl Send for MirrorRegistry {}
unsafe impl Sync for MirrorRegistry {}

impl MirrorRegistry {
    /// Empty registry with the C capacity (1024).
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            capacity: MAX_MIRRORS,
        }
    }

    /// Empty registry with a test-sized capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
            capacity,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn entries(&self) -> &[TlMirrorEnt] {
        &self.entries
    }

    /// Insert like `hostcall.c:642`: silently does not store when the
    /// table is full. Returns whether the entry was stored (the C
    /// creation path ignores it and returns the class regardless).
    pub fn insert(&mut self, ent: TlMirrorEnt) -> bool {
        if self.entries.len() >= self.capacity {
            return false;
        }
        self.entries.push(ent);
        true
    }

    /// Cache lookup by guest class (:584): the mirror class or None.
    pub fn mirror_for_guest(&self, gklass: u64) -> Option<*mut c_void> {
        self.entries
            .iter()
            .find(|e| e.guest_class == gklass)
            .map(|e| e.mirror_class)
    }

    /// `tl_guest_klass_of_class` (:553-556): reverse lookup by mirror
    /// class pointer; 0 when `cls` is not a known mirror.
    pub fn guest_for_mirror(&self, cls: *mut c_void) -> u64 {
        self.entries
            .iter()
            .find(|e| e.mirror_class == cls)
            .map(|e| e.guest_class)
            .unwrap_or(0)
    }
}

impl Default for MirrorRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// `tl_mirror_guest_super` core (:573-582): first host superclass in
/// the chain (first superclass outside guest regions), 0 when the
/// chain ends or 64 hops pass without leaving guest regions.
pub fn tl_mirror_guest_super_with(mem: &dyn GuestMemory, gklass: u64) -> u64 {
    let mut k = gklass;
    for _ in 0..MIRROR_GUEST_SUPER_MAX_HOPS {
        if k == 0 {
            break;
        }
        let sup = guest_superclass(mem, k);
        if sup == 0 {
            return 0;
        }
        if !mem.in_regions(sup, 8) {
            return sup; // first host superclass
        }
        k = sup;
    }
    0
}

/// `tl_mirror_guest_super` (tl.h:84) against real guest memory.
#[no_mangle]
pub extern "C" fn tl_mirror_guest_super(gklass: u64) -> u64 {
    tl_mirror_guest_super_with(&CMemory, gklass)
}

/// `tl_mirror_class_imp` core (:557-561): answers the guest class
/// pointer for a mirror instance/class, or the object's real class
/// when it is not a mirror. (C never registers this IMP; TODO 6.)
pub fn mirror_class_imp_with(
    reg: &MirrorRegistry,
    rt: &dyn ObjcRuntime,
    self_: *mut c_void,
) -> *mut c_void {
    let cls = rt.object_get_class(self_);
    let gk = reg.guest_for_mirror(cls);
    if gk != 0 {
        gk as *mut c_void
    } else {
        cls
    }
}

/// `tl_mirror_superclass_imp` core (:562-572): the guest superclass,
/// resolved to its mirror when the superclass is itself a guest
/// class (falling back to the raw guest pointer when mirroring
/// fails); null when `self`'s class is not a known mirror.
pub fn mirror_superclass_imp_with(
    reg: &mut MirrorRegistry,
    mem: &dyn GuestMemory,
    rt: &dyn ObjcRuntime,
    collect: MethodCollector,
    self_: *mut c_void,
) -> *mut c_void {
    let cls = rt.object_get_class(self_);
    let gk = reg.guest_for_mirror(cls);
    if gk == 0 {
        return ptr::null_mut();
    }
    let sup = guest_superclass(mem, gk);
    if sup != 0 && mem.in_regions(sup, 8) {
        let mc = reg.mirror_class_for(mem, rt, collect, sup);
        if !mc.is_null() {
            return mc;
        }
    }
    sup as *mut c_void
}

impl MirrorRegistry {
    /// `tl_mirror_class_for` core (:583-645) over explicit seams;
    /// recursion reuses this `&mut` registry. Called with the global
    /// registry by the wrappers below. See the module docs for the
    /// preserved ordering and edge semantics.
    pub fn mirror_class_for(
        &mut self,
        mem: &dyn GuestMemory,
        rt: &dyn ObjcRuntime,
        collect: MethodCollector,
        gklass: u64,
    ) -> *mut c_void {
        if let Some(mc) = self.mirror_for_guest(gklass) {
            return mc;
        }
        if !rt.rt_ready() {
            return ptr::null_mut();
        }
        let ro = guest_class_ro(mem, gklass);
        if ro == 0 || !mem.in_regions(ro, 32) {
            return ptr::null_mut();
        }
        // C reads `gsz` here (:588) and never uses it; kept so the
        // read itself (and its fault behaviour) matches.
        let _gsz = mem.rd_mem(ro.wrapping_add(RO_INSTANCE_SIZE_OFFSET), 4);

        let sup = guest_superclass(mem, gklass);
        let (super_cls, super_sz) = if sup != 0 && mem.in_regions(sup, 8) {
            // Guest superclass: mirror it recursively, size by the
            // corrected guest layout (:592-594).
            let mc = self.mirror_class_for(mem, rt, collect, sup);
            (mc, tl_corrected_size_with(mem, rt, sup))
        } else {
            // Host superclass, or none (-> NSObject) (:595-599).
            let sc = if sup != 0 {
                sup as *mut c_void
            } else {
                let nsobject = c_string("NSObject");
                rt.objc_get_class(nsobject.as_ptr())
            };
            if sc.is_null() {
                return ptr::null_mut();
            }
            let sz = if sup != 0 { rt.host_instance_size(sup) } else { 8 };
            (sc, sz)
        };
        if super_cls.is_null() {
            return ptr::null_mut();
        }

        let mut nmbuf = [0u8; GUEST_NAME_BUF_SIZE];
        let name_ptr = mem.rd_mem(ro.wrapping_add(RO_NAME_OFFSET), 8);
        // C ignores the return; nmbuf[0] was pre-zeroed (:601-602).
        let _ = guest_read_objc_str(mem, name_ptr, &mut nmbuf);
        let guest_name = bytes_to_c_string(&nmbuf);
        let mname = mirror_class_name(rt, &guest_name, gklass);

        let want_sz = tl_corrected_size_with(mem, rt, gklass);
        let extra = if want_sz > super_sz {
            (want_sz - super_sz) as usize
        } else {
            0
        };
        let mname_c = c_string(&mname);
        let cls = rt.allocate_class_pair(super_cls, mname_c.as_ptr(), 0);
        if cls.is_null() {
            return ptr::null_mut();
        }

        // NOTE (preserved from C :610-612): modern libobjc ignores
        // extraBytes in instanceSize allocation (verified
        // empirically: usable size stayed 16 with extra=333).
        // Reserve the guest ivar space with one dummy ivar instead,
        // sized to the corrected guest layout.
        if extra > 0 {
            let ivar_name = c_string(DUMMY_IVAR_NAME);
            let ivar_type = c_string(DUMMY_IVAR_TYPE);
            rt.add_ivar(cls, ivar_name.as_ptr(), extra, DUMMY_IVAR_ALIGNMENT, ivar_type.as_ptr());
        }

        let imp_forward = rt.forward_invocation_imp();
        let imp_signature = rt.method_signature_imp();
        let imp_conforms = rt.conforms_imp();
        let imp_is_kind = rt.is_kind_of_class_imp();
        // Special IMPs (:614-618); return values ignored, as in C.
        // Selector/type CStrings are bound locals so their pointers
        // plainly outlive each call.
        let specials: [(&str, *mut Imp, &str); 5] = [
            ("forwardInvocation:", imp_forward, "v@:@"),
            ("methodSignatureForSelector:", imp_signature, "@@:@"),
            ("conformsToProtocol:", imp_conforms, "B@:@"),
            ("isKindOfClass:", imp_is_kind, "B@:@"),
            ("superclass", tl_mirror_superclass_imp as *mut Imp, "@@:"),
        ];
        for (sel_name, imp, types) in specials {
            let sel_c = c_string(sel_name);
            let types_c = c_string(types);
            rt.add_method(cls, sel_c.as_ptr(), imp, types_c.as_ptr());
        }

        {
            // Register a trampoline IMP for every guest method
            // (instance + class sides) (:619-640). Both sides are
            // collected before the metaclass lookup, as in C.
            let instance_methods = collect(gklass, gklass, false);
            let metaclass = mem.rd_mem(gklass.wrapping_add(CLASS_METACLASS_OFFSET), 8);
            let class_methods = collect(metaclass, gklass, true);
            let sides: [Vec<CollectedMethod>; 2] = [instance_methods, class_methods];

            let meta = rt.object_get_class(cls);
            let trampoline = rt.trampoline_imp();
            for (side, methods) in sides.iter().enumerate() {
                let target = if side == 0 { cls } else { meta };
                if target.is_null() {
                    continue;
                }
                for m in methods {
                    if SKIP_SELECTORS.contains(&m.selector.as_str()) {
                        continue;
                    }
                    let sel_c = c_string(&m.selector);
                    let types_c = c_string(&m.types);
                    rt.add_method(target, sel_c.as_ptr(), trampoline, types_c.as_ptr());
                }
            }
        }

        rt.register_class_pair(cls);
        // Stored only now, and only if a slot is free (:642).
        self.insert(TlMirrorEnt {
            guest_class: gklass,
            mirror_class: cls,
        });

        if tl_trace_dl_enabled() {
            let sn_ptr = rt.object_get_class_name(super_cls);
            let sn: String = if sn_ptr.is_null() {
                "(null)".to_string()
            } else {
                // SAFETY: libobjc returns a valid C string or null.
                unsafe { CStr::from_ptr(sn_ptr) }.to_string_lossy().into_owned()
            };
            eprint!(
                "tl-run: mirror class for guest {} ({}) super={} ({}) super_sz={} want={} extra={}\n",
                c_hex(gklass),
                guest_name,
                c_ptr(super_cls),
                sn,
                super_sz,
                want_sz,
                extra
            );
        }
        cls
    }
}

// ---------------------------------------------------------------------------
// Instance allocation decision (hostcall.c:646-663)
// ---------------------------------------------------------------------------

/// `guest_alloc_instance` core (:648-663): a mirror object when the
/// guest class chain reaches a host superclass, else a plain
/// `calloc`'d guest object (minimum size 8, guest class stored as
/// `isa`); 0 when even `calloc` fails.
pub fn guest_alloc_instance_with(
    reg: &mut MirrorRegistry,
    mem: &dyn GuestMemory,
    rt: &dyn ObjcRuntime,
    collect: MethodCollector,
    gklass: u64,
) -> u64 {
    let hs = tl_mirror_guest_super_with(mem, gklass);
    if hs != 0 {
        let mc = reg.mirror_class_for(mem, rt, collect, gklass);
        if !mc.is_null() {
            let obj = rt.create_instance(mc, 0);
            if !obj.is_null() {
                return obj as usize as u64;
            }
        }
    }
    let ro = guest_class_ro(mem, gklass);
    let mut isz: u32 = if ro != 0 && mem.in_regions(ro, 32) {
        mem.rd_mem(ro.wrapping_add(RO_INSTANCE_SIZE_OFFSET), 4) as u32
    } else {
        0
    };
    if isz < 8 {
        isz = 8;
    }
    // SAFETY: plain calloc(1, isz) exactly as in C; result is
    // max-aligned or null.
    let obj = unsafe { calloc(1, isz as usize) } as *mut u8;
    if !obj.is_null() {
        // SAFETY: calloc succeeded with >= 8 bytes; aligned for u64.
        unsafe { ptr::write(obj as *mut u64, gklass) };
    }
    obj as usize as u64
}

// ---------------------------------------------------------------------------
// Global binding over the C-owned seams (hostcall.c:551 globals)
// ---------------------------------------------------------------------------

/// The `tl_mirrors` table. DEVIATION D1: C has no lock (TODO 5).
static TL_MIRRORS: Mutex<MirrorRegistry> = Mutex::new(MirrorRegistry::new());

fn lock_mirrors() -> MutexGuard<'static, MirrorRegistry> {
    // Poison can only mean a panic mid-creation; recover the table
    // rather than wedging every later mirror lookup.
    TL_MIRRORS.lock().unwrap_or_else(|p| p.into_inner())
}

/// Convert the C collector's parallel `char **` outputs (:622-626)
/// into owned pairs, freeing each collected string as C does at
/// :639. Runs against the real `guest_collect_methods` (TODO 3).
fn collect_methods_c(
    start_node: u64,
    kc_class: u64,
    class_method: bool,
) -> Vec<CollectedMethod> {
    let mut sels: Vec<*mut c_char> = vec![ptr::null_mut(); MAX_COLLECTED_METHODS];
    let mut typs: Vec<*mut c_char> = vec![ptr::null_mut(); MAX_COLLECTED_METHODS];
    // SAFETY: buffers hold `MAX_COLLECTED_METHODS` pointers each and
    // `maxout` is that capacity, exactly as the C calloc pair at :624.
    let n_raw = unsafe {
        guest_collect_methods(
            start_node,
            kc_class,
            class_method as c_int,
            sels.as_mut_ptr(),
            typs.as_mut_ptr(),
            MAX_COLLECTED_METHODS as c_int,
        )
    };
    // DEVIATION D3: clamp instead of trusting the count.
    let n = if n_raw < 0 {
        0
    } else {
        (n_raw as usize).min(MAX_COLLECTED_METHODS)
    };
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let read = |p: *mut c_char| -> String {
            if p.is_null() {
                String::new()
            } else {
                // SAFETY: collector-owned NUL-terminated strings,
                // freed just below after copying.
                unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
            }
        };
        let selector = read(sels[i]);
        let types = read(typs[i]);
        // SAFETY: collector `strdup`d these (free(NULL) is a no-op,
        // as at hostcall.c:639).
        unsafe {
            free(sels[i] as *mut c_void);
            free(typs[i] as *mut c_void);
        }
        out.push(CollectedMethod { selector, types });
    }
    out
}

/// `tl_mirror_class_imp` (:557-561) as an IMP against the global
/// registry. Never registered in C (TODO 6); kept for parity.
#[no_mangle]
pub extern "C" fn tl_mirror_class_imp(self_: *mut c_void, _cmd: *mut c_void) -> *mut c_void {
    let reg = lock_mirrors();
    mirror_class_imp_with(&reg, &LibObjcRuntime, self_)
}

/// `tl_mirror_superclass_imp` (:562-572) as an IMP against the global
/// registry; this address is what mirror creation registers for the
/// `superclass` selector.
#[no_mangle]
pub extern "C" fn tl_mirror_superclass_imp(
    self_: *mut c_void,
    _cmd: *mut c_void,
) -> *mut c_void {
    let collect = |a: u64, b: u64, c: bool| collect_methods_c(a, b, c);
    let mut reg = lock_mirrors();
    mirror_superclass_imp_with(&mut reg, &CMemory, &LibObjcRuntime, &collect, self_)
}

/// `tl_mirror_class_for` (:583) against the global registry and the
/// real C memory/runtime/collector.
pub fn tl_mirror_class_for(gklass: u64) -> *mut c_void {
    let collect = |a: u64, b: u64, c: bool| collect_methods_c(a, b, c);
    let mut reg = lock_mirrors();
    reg.mirror_class_for(&CMemory, &LibObjcRuntime, &collect, gklass)
}

/// `guest_alloc_instance` (:648) against the global registry.
pub fn guest_alloc_instance(gklass: u64) -> u64 {
    let collect = |a: u64, b: u64, c: bool| collect_methods_c(a, b, c);
    let mut reg = lock_mirrors();
    guest_alloc_instance_with(&mut reg, &CMemory, &LibObjcRuntime, &collect, gklass)
}

// ---------------------------------------------------------------------------
// Tests: recording fake runtime + byte-map fake guest memory. The
// libobjc/C wrappers above are not exercised (they would need the
// host runtime); every C branch of the mirror block is.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, HashMap, HashSet};

    const GUEST_BASE: u64 = 0x1_0000_0000;
    const HOST_SUPER: u64 = 0x7FFF_0000;
    const HOST_SUPER_SIZE: u32 = 16;
    const NSObject_FAKE: usize = 0xE000_0000;
    const EXISTING_FAKE: usize = 0xE000_1000;
    const FWD_IMP: usize = 0xF0_01;
    const SIG_IMP: usize = 0xF0_02;
    const CONF_IMP: usize = 0xF0_03;
    const KIND_IMP: usize = 0xF0_04;
    const TRAMP_IMP: usize = 0xF0_05;

    fn read_cstr(p: *const c_char) -> String {
        if p.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        }
    }

    #[derive(Default)]
    struct FakeRuntime {
        ready: Cell<bool>,
        allocate_fail: bool,
        create_fail: bool,
        existing_names: HashSet<String>,
        host_sizes: HashMap<u64, u32>,
        next: Cell<usize>,
        known_classes: RefCell<HashSet<usize>>,
        class_meta: RefCell<HashMap<usize, usize>>,
        instance_class: RefCell<HashMap<usize, usize>>,
        allocations: RefCell<Vec<(usize, String, usize)>>,
        ivars: RefCell<Vec<(usize, String, usize, u8, String)>>,
        methods: RefCell<Vec<(usize, String, usize, String)>>,
        registered: RefCell<Vec<usize>>,
    }

    impl FakeRuntime {
        fn new() -> Self {
            Self {
                ready: Cell::new(true),
                next: Cell::new(0x1000_0000),
                ..Default::default()
            }
        }

        fn next_id(&self) -> usize {
            let id = self.next.get();
            self.next.set(id + 0x1000);
            id
        }

        fn set_instance_class(&self, obj: usize, cls: usize) {
            self.instance_class.borrow_mut().insert(obj, cls);
        }
    }

    impl ObjcRuntime for FakeRuntime {
        fn rt_ready(&self) -> bool {
            self.ready.get()
        }

        fn objc_get_class(&self, name: *const c_char) -> *mut c_void {
            let n = read_cstr(name);
            if n == "NSObject" {
                NSObject_FAKE as *mut c_void
            } else if self.existing_names.contains(&n) {
                EXISTING_FAKE as *mut c_void
            } else {
                ptr::null_mut()
            }
        }

        fn allocate_class_pair(
            &self,
            superclass: *mut c_void,
            name: *const c_char,
            extra_bytes: usize,
        ) -> *mut c_void {
            self.allocations.borrow_mut().push((
                superclass as usize,
                read_cstr(name),
                extra_bytes,
            ));
            if self.allocate_fail {
                return ptr::null_mut();
            }
            let id = self.next_id();
            self.known_classes.borrow_mut().insert(id);
            id as *mut c_void
        }

        fn add_ivar(
            &self,
            cls: *mut c_void,
            name: *const c_char,
            size: usize,
            alignment: u8,
            typ: *const c_char,
        ) -> c_int {
            self.ivars.borrow_mut().push((
                cls as usize,
                read_cstr(name),
                size,
                alignment,
                read_cstr(typ),
            ));
            1
        }

        fn add_method(
            &self,
            cls: *mut c_void,
            sel_name: *const c_char,
            imp: *mut Imp,
            types: *const c_char,
        ) -> c_int {
            self.methods.borrow_mut().push((
                cls as usize,
                read_cstr(sel_name),
                imp as usize,
                read_cstr(types),
            ));
            1
        }

        fn register_class_pair(&self, cls: *mut c_void) {
            self.registered.borrow_mut().push(cls as usize);
        }

        fn object_get_class(&self, obj: *mut c_void) -> *mut c_void {
            let addr = obj as usize;
            // Bind first: a RefCell borrow temporary in an `if`
            // condition would live across the body and panic on the
            // `borrow_mut` below.
            let is_known_class = self.known_classes.borrow().contains(&addr);
            if is_known_class {
                let mut meta = self.class_meta.borrow_mut();
                if let Some(&m) = meta.get(&addr) {
                    return m as *mut c_void;
                }
                let m = self.next_id();
                meta.insert(addr, m);
                self.known_classes.borrow_mut().insert(m);
                return m as *mut c_void;
            }
            match self.instance_class.borrow().get(&addr) {
                Some(&cls) => cls as *mut c_void,
                None => ptr::null_mut(),
            }
        }

        fn object_get_class_name(&self, _cls: *mut c_void) -> *const c_char {
            ptr::null()
        }

        fn create_instance(&self, cls: *mut c_void, _extra_bytes: usize) -> *mut c_void {
            if self.create_fail {
                return ptr::null_mut();
            }
            let id = self.next_id();
            self.instance_class.borrow_mut().insert(id, cls as usize);
            id as *mut c_void
        }

        fn host_instance_size(&self, hostcls: u64) -> u32 {
            if hostcls == 0 {
                8
            } else {
                self.host_sizes.get(&hostcls).copied().unwrap_or(8)
            }
        }

        fn forward_invocation_imp(&self) -> *mut Imp {
            FWD_IMP as *mut Imp
        }
        fn method_signature_imp(&self) -> *mut Imp {
            SIG_IMP as *mut Imp
        }
        fn conforms_imp(&self) -> *mut Imp {
            CONF_IMP as *mut Imp
        }
        fn is_kind_of_class_imp(&self) -> *mut Imp {
            KIND_IMP as *mut Imp
        }
        fn trampoline_imp(&self) -> *mut Imp {
            TRAMP_IMP as *mut Imp
        }
    }

    struct FakeMemory {
        bytes: BTreeMap<u64, u8>,
        regions: Vec<(u64, u64)>,
    }

    impl FakeMemory {
        fn new() -> Self {
            Self {
                bytes: BTreeMap::new(),
                // Sized to cover the 70-class hop-cap chain
                // (offsets up to 71 * 0x1_0000).
                regions: vec![(GUEST_BASE, GUEST_BASE + 0x100_0000)],
            }
        }

        fn set_byte(&mut self, addr: u64, b: u8) {
            self.bytes.insert(addr, b);
        }

        fn set_u64(&mut self, addr: u64, v: u64) {
            for i in 0..8 {
                self.set_byte(addr + i, (v >> (8 * i)) as u8);
            }
        }

        fn set_u32(&mut self, addr: u64, v: u32) {
            for i in 0..4 {
                self.set_byte(addr + i, (v >> (8 * i)) as u8);
            }
        }

        fn set_cstr(&mut self, addr: u64, s: &str) {
            for (i, b) in s.bytes().enumerate() {
                self.set_byte(addr + i as u64, b);
            }
            self.set_byte(addr + s.len() as u64, 0);
        }
    }

    impl GuestMemory for FakeMemory {
        fn rd_mem(&self, addr: u64, size: c_int) -> u64 {
            // Call sites in this slice use sizes 1/4/8 only; clamp
            // defensively (the fake has no wider reads to model).
            let n = if size <= 0 {
                0
            } else {
                (size as u32).min(8)
            };
            let mut v = 0u64;
            for i in 0..n as u64 {
                let b = self.bytes.get(&(addr + i)).copied().unwrap_or(0);
                v |= (b as u64) << (8 * i);
            }
            v
        }

        fn in_regions(&self, addr: u64, size: u64) -> bool {
            let end = addr.wrapping_add(size);
            end >= addr
                && self
                    .regions
                    .iter()
                    .any(|&(lo, hi)| addr >= lo && end <= hi)
        }
    }

    /// Lay out a guest class at `addr` (superclass, fake metaclass,
    /// ro with instance size + name, no ivars). Stride classes by
    /// 0x1_0000 so ro/name slots at +0x8000/+0x9000 never collide.
    fn add_guest_class(
        mem: &mut FakeMemory,
        addr: u64,
        superclass: u64,
        name: &str,
        instance_size: u32,
    ) {
        mem.set_u64(addr, 0xDEAD_0000); // metaclass start-node value
        mem.set_u64(addr + CLASS_SUPERCLASS_OFFSET, superclass);
        let ro = addr + 0x8000;
        mem.set_u64(addr + CLASS_RO_OFFSET, ro);
        mem.set_u32(ro + RO_INSTANCE_SIZE_OFFSET, instance_size);
        let name_ptr = addr + 0x9000;
        mem.set_cstr(name_ptr, name);
        mem.set_u64(ro + RO_NAME_OFFSET, name_ptr);
        mem.set_u64(ro + RO_IVARS_OFFSET, 0);
    }

    fn no_methods(
        _start: u64,
        _kc: u64,
        _class_method: bool,
    ) -> Vec<CollectedMethod> {
        Vec::new()
    }

    fn runtime_with_host_super() -> FakeRuntime {
        let mut rt = FakeRuntime::new();
        rt.host_sizes.insert(HOST_SUPER, HOST_SUPER_SIZE);
        rt
    }

    #[test]
    fn guest_super_walks_to_first_host_class() {
        let g1 = GUEST_BASE + 0x1_0000;
        let g2 = GUEST_BASE + 0x2_0000;
        let mut mem = FakeMemory::new();
        mem.set_u64(g1 + 8, g2);
        mem.set_u64(g2 + 8, HOST_SUPER);
        assert_eq!(tl_mirror_guest_super_with(&mem, g1), HOST_SUPER);
        assert_eq!(tl_mirror_guest_super_with(&mem, g2), HOST_SUPER);
        // Null superclass ends the chain; a directly-host superclass
        // is returned as-is; zero class has no chain.
        mem.set_u64(g2 + 8, 0);
        assert_eq!(tl_mirror_guest_super_with(&mem, g2), 0);
        assert_eq!(tl_mirror_guest_super_with(&mem, 0), 0);
    }

    #[test]
    fn guest_super_hop_cap_returns_zero() {
        // 70 guest classes ending in a host superclass: the 64-hop
        // cap fires first, exactly as in C (:575).
        let mut mem = FakeMemory::new();
        let first = GUEST_BASE + 0x1_0000;
        for i in 0..70u64 {
            let addr = GUEST_BASE + (i + 1) * 0x1_0000;
            let sup = if i == 69 {
                HOST_SUPER
            } else {
                GUEST_BASE + (i + 2) * 0x1_0000
            };
            mem.set_u64(addr + 8, sup);
        }
        assert_eq!(tl_mirror_guest_super_with(&mem, first), 0);
        // Fewer than 64 guest hops still reaches the host class.
        let near = GUEST_BASE + 67 * 0x1_0000;
        assert_eq!(tl_mirror_guest_super_with(&mem, near), HOST_SUPER);
    }

    #[test]
    fn corrected_size_without_ivars_uses_host_delta() {
        // No ivar list: assumed=8 (:700), host super size 16 ->
        // delta 8, corrected = guest ro size 40 + 8.
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, g, HOST_SUPER, "NoIvars", 40);
        let rt = runtime_with_host_super();
        assert_eq!(tl_guest_ro_instance_size(&mem, g), 40);
        assert_eq!(tl_guest_min_ivar_offset(&mem, g), NO_IVAR_OFFSET);
        assert_eq!(tl_layout_delta(&mem, &rt, g, 0), 8);
        assert_eq!(tl_corrected_size_with(&mem, &rt, g), 48);
    }

    #[test]
    fn corrected_size_with_ivars_uses_min_offset() {
        // One ivar at offset 16: assumed=16, delta=0, corrected is
        // the guest ro size verbatim.
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, g, HOST_SUPER, "WithIvars", 40);
        let ro = g + 0x8000;
        let ivars = g + 0xA000;
        mem.set_u64(ro + RO_IVARS_OFFSET, ivars);
        mem.set_u32(ivars, 32); // entsize
        mem.set_u32(ivars + 4, 1); // cnt
        let slot = g + 0xA100;
        mem.set_u64(ivars + 8, slot);
        mem.set_u32(slot, 16);
        let rt = runtime_with_host_super();
        assert_eq!(tl_guest_min_ivar_offset(&mem, g), 16);
        assert_eq!(tl_corrected_size_with(&mem, &rt, g), 40);
    }

    #[test]
    fn guest_read_objc_str_preserves_c_edges() {
        let mut mem = FakeMemory::new();
        let p = GUEST_BASE + 0x1000;
        mem.set_cstr(p, "Hello");
        let mut buf = [0u8; 16];
        assert!(guest_read_objc_str(&mem, p, &mut buf));
        assert_eq!(bytes_to_c_string(&buf), "Hello");

        // Invalid pointer: false, buffer untouched.
        let mut buf = [b'X'; 8];
        assert!(!guest_read_objc_str(&mem, 0, &mut buf));
        assert_eq!(buf, [b'X'; 8]);

        // Non-printable first byte: false, buffer untouched.
        mem.set_byte(p, 0x01);
        let mut buf = [b'Y'; 8];
        assert!(!guest_read_objc_str(&mem, p, &mut buf));
        assert_eq!(buf, [b'Y'; 8]);

        // Non-printable later byte truncates the string there.
        mem.set_cstr(p, "AB");
        mem.set_byte(p + 2, 0x7F);
        mem.set_byte(p + 3, b'C');
        mem.set_byte(p + 4, 0);
        let mut buf = [0u8; 8];
        assert!(guest_read_objc_str(&mem, p, &mut buf));
        assert_eq!(bytes_to_c_string(&buf), "AB");

        // Buffer-filling string loses its last byte to the terminator.
        let mut small = [0u8; 4];
        mem.set_cstr(p, "ABCDEF");
        assert!(guest_read_objc_str(&mem, p, &mut small));
        // i+1 < 4 stores 3 chars; buf[3] is then forced to NUL.
        assert_eq!(bytes_to_c_string(&small), "ABC");
    }

    #[test]
    fn mirror_creation_host_super_full_order() {
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        // ro size 40, no ivars => corrected 48 (see size test);
        // host super size 16 => dummy ivar extra = 32.
        add_guest_class(&mut mem, g, HOST_SUPER, "MyGuest", 40);
        let rt = runtime_with_host_super();
        let collect = |_start: u64, _kc: u64, class_method: bool| {
            if class_method {
                vec![CollectedMethod {
                    selector: "make".to_string(),
                    types: "@@:".to_string(),
                }]
            } else {
                vec![
                    CollectedMethod {
                        selector: "doThing".to_string(),
                        types: "v@:".to_string(),
                    },
                    // Skipped by the trampoline loop; the special
                    // IMP registration must be the only forward one.
                    CollectedMethod {
                        selector: "forwardInvocation:".to_string(),
                        types: "v@:@".to_string(),
                    },
                ]
            }
        };
        let mut reg = MirrorRegistry::new();
        let cls = reg.mirror_class_for(&mem, &rt, &collect, g);
        assert!(!cls.is_null());
        assert_eq!(reg.mirror_for_guest(g), Some(cls));
        assert_eq!(reg.guest_for_mirror(cls), g);

        // Allocation: host superclass, guest name (no host clash), 0 extra.
        assert_eq!(
            rt.allocations.borrow().as_slice(),
            &[(HOST_SUPER as usize, "MyGuest".to_string(), 0)]
        );
        // Dummy ivar sizing (:613).
        assert_eq!(
            rt.ivars.borrow().as_slice(),
            &[(cls as usize, "tl_space".to_string(), 32, 3, "@".to_string())]
        );

        let methods = rt.methods.borrow();
        let meta = {
            let m = rt.class_meta.borrow();
            *m.get(&(cls as usize)).unwrap()
        };
        let special: Vec<(&str, usize, &str)> = methods
            .iter()
            .filter(|(target, sel, _, _)| {
                *target == cls as usize
                    && matches!(
                        sel.as_str(),
                        "forwardInvocation:"
                            | "methodSignatureForSelector:"
                            | "conformsToProtocol:"
                            | "isKindOfClass:"
                            | "superclass"
                    )
            })
            .map(|(_, sel, imp, ty)| (sel.as_str(), *imp, ty.as_str()))
            .collect();
        assert_eq!(
            special,
            vec![
                ("forwardInvocation:", FWD_IMP, "v@:@"),
                ("methodSignatureForSelector:", SIG_IMP, "@@:@"),
                ("conformsToProtocol:", CONF_IMP, "B@:@"),
                ("isKindOfClass:", KIND_IMP, "B@:@"),
                ("superclass", tl_mirror_superclass_imp as usize, "@@:"),
            ]
        );
        // Exactly one forwardInvocation: (special), trampoline ones
        // only for doThing (instance) and make (metaclass).
        assert_eq!(
            methods
                .iter()
                .filter(|(_, s, _, _)| s == "forwardInvocation:")
                .count(),
            1
        );
        assert!(methods.iter().any(|(t, s, imp, ty)| {
            *t == cls as usize && s == "doThing" && *imp == TRAMP_IMP && ty == "v@:"
        }));
        assert!(methods.iter().any(|(t, s, imp, ty)| {
            *t == meta && s == "make" && *imp == TRAMP_IMP && ty == "@@:"
        }));
        assert_eq!(rt.registered.borrow().as_slice(), &[cls as usize]);

        // Cached: a second call allocates nothing new.
        let again = reg.mirror_class_for(&mem, &rt, &collect, g);
        assert_eq!(again, cls);
        assert_eq!(rt.allocations.borrow().len(), 1);
    }

    #[test]
    fn mirror_creation_recurses_for_guest_superclass() {
        let parent = GUEST_BASE + 0x1_0000;
        let child = GUEST_BASE + 0x2_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, parent, HOST_SUPER, "Parent", 24);
        add_guest_class(&mut mem, child, parent, "Child", 32);
        let rt = runtime_with_host_super();
        let mut reg = MirrorRegistry::new();
        let child_cls = reg.mirror_class_for(&mem, &rt, &no_methods, child);
        assert!(!child_cls.is_null());
        let parent_cls = reg.mirror_for_guest(parent).unwrap();
        // Child allocated with the parent's *mirror* as superclass.
        let allocs = rt.allocations.borrow();
        assert_eq!(allocs.len(), 2);
        assert_eq!(allocs[1].0, parent_cls as usize);
        assert_eq!(allocs[1].1, "Child");
        assert_eq!(reg.guest_for_mirror(child_cls), child);
    }

    #[test]
    fn mirror_creation_no_super_uses_nsobject() {
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        // ro 8 + delta (8 assumed vs 8 NSObject) = 8; super_sz 8 => no dummy ivar.
        add_guest_class(&mut mem, g, 0, "Root", 8);
        let rt = runtime_with_host_super();
        let mut reg = MirrorRegistry::new();
        let cls = reg.mirror_class_for(&mem, &rt, &no_methods, g);
        assert!(!cls.is_null());
        assert_eq!(rt.allocations.borrow()[0].0, NSObject_FAKE);
        assert!(rt.ivars.borrow().is_empty());
    }

    #[test]
    fn mirror_naming_collision_and_empty() {
        // Host class of the same name exists => TlM suffix (:604-605).
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, g, HOST_SUPER, "Clash", 16);
        let mut rt = runtime_with_host_super();
        rt.existing_names.insert("Clash".to_string());
        let mut reg = MirrorRegistry::new();
        let cls = reg.mirror_class_for(&mem, &rt, &no_methods, g);
        assert!(!cls.is_null());
        assert_eq!(
            rt.allocations.borrow()[0].1,
            format!("ClashTlM{g:x}")
        );

        // Unreadable name pointer => "GuestTlM…" (:605).
        let g2 = GUEST_BASE + 0x2_0000;
        add_guest_class(&mut mem, g2, HOST_SUPER, "Whatever", 16);
        mem.set_u64(g2 + 0x8000 + RO_NAME_OFFSET, 0);
        let cls2 = reg.mirror_class_for(&mem, &rt, &no_methods, g2);
        assert!(!cls2.is_null());
        assert_eq!(
            rt.allocations.borrow()[1].1,
            format!("GuestTlM{g2:x}")
        );
    }

    #[test]
    fn mirror_creation_failures_return_null_uncached() {
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, g, HOST_SUPER, "Fragile", 16);

        // Runtime not ready: cache misses never reach allocate.
        let mut rt = runtime_with_host_super();
        rt.ready.set(false);
        let mut reg = MirrorRegistry::new();
        assert!(reg.mirror_class_for(&mem, &rt, &no_methods, g).is_null());
        assert_eq!(reg.len(), 0);

        // Allocate failure: null, nothing stored.
        let mut rt = runtime_with_host_super();
        rt.allocate_fail = true;
        assert!(reg.mirror_class_for(&mem, &rt, &no_methods, g).is_null());
        assert_eq!(reg.len(), 0);

        // But the cache is consulted before readiness: once created,
        // a dead runtime still returns the cached mirror (:584).
        let rt = runtime_with_host_super();
        let cls = reg.mirror_class_for(&mem, &rt, &no_methods, g);
        assert!(!cls.is_null());
        assert_eq!(reg.mirror_class_for(&mem, &rt, &no_methods, g), cls);
        let dead = FakeRuntime::new();
        dead.ready.set(false);
        assert_eq!(reg.mirror_class_for(&mem, &dead, &no_methods, g), cls);
    }

    #[test]
    fn mirror_creation_invalid_ro_returns_null() {
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        mem.set_u64(g + CLASS_RO_OFFSET, 0);
        let rt = runtime_with_host_super();
        let mut reg = MirrorRegistry::new();
        assert!(reg.mirror_class_for(&mem, &rt, &no_methods, g).is_null());
        assert!(rt.allocations.borrow().is_empty());
    }

    #[test]
    fn registry_full_still_returns_class_but_does_not_store() {
        let g1 = GUEST_BASE + 0x1_0000;
        let g2 = GUEST_BASE + 0x2_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, g1, HOST_SUPER, "One", 16);
        add_guest_class(&mut mem, g2, HOST_SUPER, "Two", 16);
        let rt = runtime_with_host_super();
        let mut reg = MirrorRegistry::with_capacity(1);
        let c1 = reg.mirror_class_for(&mem, &rt, &no_methods, g1);
        let c2 = reg.mirror_class_for(&mem, &rt, &no_methods, g2);
        assert!(!c1.is_null() && !c2.is_null() && c1 != c2);
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.mirror_for_guest(g2), None);
        assert_eq!(reg.guest_for_mirror(c2), 0);
    }

    #[test]
    fn superclass_imp_resolves_guest_and_host() {
        let parent = GUEST_BASE + 0x1_0000;
        let child = GUEST_BASE + 0x2_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, parent, HOST_SUPER, "Parent", 16);
        add_guest_class(&mut mem, child, parent, "Child", 16);
        let rt = runtime_with_host_super();
        let mut reg = MirrorRegistry::new();
        let child_cls = reg.mirror_class_for(&mem, &rt, &no_methods, child);
        let parent_cls = reg.mirror_for_guest(parent).unwrap();

        // Instance of the child mirror: superclass is the parent mirror.
        let obj = 0xABCD_0000usize;
        rt.set_instance_class(obj, child_cls as usize);
        let sup = mirror_superclass_imp_with(
            &mut reg,
            &mem,
            &rt,
            &no_methods,
            obj as *mut c_void,
        );
        assert_eq!(sup, parent_cls);

        // Instance of the parent mirror: superclass is the raw host class.
        let obj2 = 0xABCD_1000usize;
        rt.set_instance_class(obj2, parent_cls as usize);
        let sup2 = mirror_superclass_imp_with(
            &mut reg,
            &mem,
            &rt,
            &no_methods,
            obj2 as *mut c_void,
        );
        assert_eq!(sup2 as usize as u64, HOST_SUPER);

        // Unknown object: null (:565).
        let sup3 = mirror_superclass_imp_with(
            &mut reg,
            &mem,
            &rt,
            &no_methods,
            0x1234usize as *mut c_void,
        );
        assert!(sup3.is_null());
    }

    #[test]
    fn class_imp_returns_guest_class_for_mirror_instances() {
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, g, HOST_SUPER, "MirrorMe", 16);
        let rt = runtime_with_host_super();
        let mut reg = MirrorRegistry::new();
        let cls = reg.mirror_class_for(&mem, &rt, &no_methods, g);
        let obj = 0xABCD_2000usize;
        rt.set_instance_class(obj, cls as usize);
        let got = mirror_class_imp_with(&reg, &rt, obj as *mut c_void);
        assert_eq!(got as usize as u64, g);
    }

    #[test]
    fn alloc_instance_mirror_when_chain_reaches_host() {
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, g, HOST_SUPER, "AllocMirror", 16);
        let rt = runtime_with_host_super();
        let mut reg = MirrorRegistry::new();
        let obj = guest_alloc_instance_with(&mut reg, &mem, &rt, &no_methods, g);
        assert_ne!(obj, 0);
        // The returned object is a host instance of the mirror class.
        let cls = reg.mirror_for_guest(g).unwrap();
        assert_eq!(rt.instance_class.borrow().get(&(obj as usize)), Some(&(cls as usize)));
    }

    #[test]
    fn alloc_instance_calloc_fallback_without_host_super() {
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, g, 0, "AllocPlain", 24);
        let rt = runtime_with_host_super();
        let mut reg = MirrorRegistry::new();
        let obj = guest_alloc_instance_with(&mut reg, &mem, &rt, &no_methods, g);
        assert_ne!(obj, 0);
        assert!(reg.is_empty(), "no mirror created on the calloc path");
        // SAFETY: obj is a live calloc block of >= 24 bytes.
        let isa = unsafe { ptr::read(obj as *const u64) };
        assert_eq!(isa, g);
        // SAFETY: pairs with the calloc in guest_alloc_instance_with.
        unsafe { free(obj as *mut c_void) };
    }

    #[test]
    fn alloc_instance_falls_back_when_mirror_fails() {
        let g = GUEST_BASE + 0x1_0000;
        let mut mem = FakeMemory::new();
        add_guest_class(&mut mem, g, HOST_SUPER, "AllocFallback", 16);
        // Host superclass in chain, but mirror creation fails:
        // falls through to calloc with isa = guest class (:657-662).
        let mut rt = runtime_with_host_super();
        rt.allocate_fail = true;
        let mut reg = MirrorRegistry::new();
        let obj = guest_alloc_instance_with(&mut reg, &mem, &rt, &no_methods, g);
        assert_ne!(obj, 0);
        let isa = unsafe { ptr::read(obj as *const u64) };
        assert_eq!(isa, g);
        unsafe { free(obj as *mut c_void) };

        // Same when createInstance itself fails (:652-655).
        let mut rt = runtime_with_host_super();
        rt.create_fail = true;
        let obj = guest_alloc_instance_with(&mut reg, &mem, &rt, &no_methods, g);
        assert_ne!(obj, 0);
        let isa = unsafe { ptr::read(obj as *const u64) };
        assert_eq!(isa, g);
        unsafe { free(obj as *mut c_void) };
    }
}
