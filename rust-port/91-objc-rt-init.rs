//! Slice 91 — `objc_rt_init()`: one-shot resolution of the host
//! Objective-C runtime function table.
//!
//! C sources ported:
//! - `src/hostcall.c:232-267` and `:277` — the `tl_*_fn` typedefs and the
//!   file-static `p_*_fn` globals they type (`p_sel_registerName_fn`,
//!   `p_object_getClass_fn`, `p_getinst_fn`/`p_getcls_fn`, `p_getenc_fn`,
//!   `p_sizealign_fn`, `p_sel_getName_fn`, `p_objc_getClass_fn`,
//!   `p_class_addMethod_fn`, `p_class_addIvar_fn`,
//!   `p_allocateClassPair_fn`, `p_registerClassPair_fn`,
//!   `p_class_createInstance_fn`, `p_object_setIvar_fn`,
//!   `p_object_getIvar_fn`, `p_objc_msgSend_fn`,
//!   `p_objc_msgSend_stret_fn`, `p_class_getInstanceSize_fn`,
//!   `p_class_isMetaClass_fn`, `p_class_getSuperclass_fn`).
//! - `src/hostcall.c:286-313` — `objc_rt_ready`/`objc_rt_tried` and
//!   `objc_rt_init()` itself: `dlopen` libobjc and CoreFoundation,
//!   `dlsym` the 19 symbols below in C order, and report readiness.
//!
//! Resolution order and readiness, exactly as in C: after
//! `dlopen("/usr/lib/libobjc.A.dylib", RTLD_NOW|RTLD_GLOBAL)` succeeds,
//! resolve `sel_registerName`, `object_getClass`,
//! `class_getInstanceMethod`, `class_getClassMethod`,
//! `method_getTypeEncoding`; then
//! `dlopen("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", RTLD_NOW|RTLD_GLOBAL)`
//! and, only if that handle is non-null, `NSGetSizeAndAlignment` from it;
//! then `sel_getName`, `objc_getClass`, `class_addMethod`, `class_addIvar`,
//! `objc_allocateClassPair`, `objc_registerClassPair`,
//! `class_createInstance`, `object_setIvar`, `object_getIvar`,
//! `objc_msgSend`, `objc_msgSend_stret`, `class_getInstanceSize`,
//! `class_isMetaClass`, `class_getSuperclass` from libobjc. Readiness
//! (`objc_rt_ready`) requires exactly five of them: `sel_registerName`,
//! `object_getClass`, `class_getInstanceMethod`,
//! `method_getTypeEncoding`, and `NSGetSizeAndAlignment`. The other
//! fourteen may be missing while the runtime still counts as ready.
//!
//! Only `std` is used — no external crates; `dlopen`/`dlsym` are declared
//! directly below.
//!
//! TODOs / preserved C quirks (do not "fix" without diverging from C):
//! - Try-once latch: C sets `objc_rt_tried = 1` before the first
//!   `dlopen` and never retries, whatever the outcome — a failed libobjc
//!   `dlopen`, a failed CoreFoundation `dlopen` (which leaves
//!   `NSGetSizeAndAlignment` unresolved and therefore not ready), or any
//!   other missing required symbol all latch the failure for process
//!   life. The `OnceLock` below is the Rust form of that latch: the
//!   initializer runs at most once and its result — including the
//!   all-null table when libobjc fails to open — is cached forever.
//!   In particular there is no `RTLD_DEFAULT` fallback here (unlike
//!   `resolve_symbol` at `hostcall.c:102-127`). One deliberate
//!   strengthening: C's plain `int` flags are unsynchronized, so
//!   concurrent first callers can double-run the resolution and race
//!   the globals; `OnceLock` makes it exactly-once with safe
//!   publication. Sequential semantics are identical.
//! - Partial table on failure: when readiness fails, C returns 0 but
//!   keeps every successfully resolved pointer in its globals, and some
//!   consumers check a pointer directly without re-gating on readiness
//!   (`tl_host_instance_size` at `hostcall.c:278-280`,
//!   `tl_class_is_kind` at `:268-276`). This port likewise caches the
//!   partially resolved table; callers must not treat `!ready` as
//!   "all pointers null".
//! - Readiness is knowingly narrower than the table: e.g.
//!   `tl_mirror_class_for` (`hostcall.c:585`) re-checks
//!   `p_allocateClassPair_fn` after a successful `objc_rt_init()` and
//!   can still fail. Do not tighten readiness to all 19 symbols — that
//!   would change observable behaviour at every `objc_rt_init()` call
//!   site (`:521`, `:585`, `:1126`).
//! - Handles are never closed: C keeps `lo`/`cf` in locals and never
//!   calls `dlclose`. Preserved — the handles are stored in the table
//!   for the process lifetime and never released; the function pointers
//!   must stay valid, so do not add `dlclose` at integration.
//! - Typedef quirks kept from C: `objc_getClass` uses `tl_objclass_fn`
//!   (`void *(*)(void *)`), so its argument is spelled `*mut c_void`
//!   here even though the real libobjc parameter is `const char *`
//!   (pointer-sized either way; C callers pass string literals through
//!   the `void *` parameter, e.g. `hostcall.c:522`). `objc_msgSend`/
//!   `objc_msgSend_stret` use `long (*)(void *, void *, ...)`; C call
//!   sites immediately re-cast the pointer to the concrete signature
//!   they need (`host_msg_id`/`host_msg_long`/`host_msg_cstr`,
//!   `hostcall.c:766-768`), and Rust callers likewise reinterpret the
//!   field rather than calling it expecting a typed return.
//! - Integration: replace the C file-statics (`hostcall.c:238-267`,
//!   `:277`, `:286`) with `objc_rt()`/`objc_rt_init()` from this slice;
//!   the consumers listed above belong to their own slices. Dedupe
//!   the `dlopen`/`dlsym` declarations and the `RTLD_*` constants with
//!   any other slice that declares them, keeping exactly one copy.

use std::os::raw::{c_char, c_int, c_long, c_uchar, c_ulong, c_void};
use std::sync::OnceLock;

/// `RTLD_NOW` / `RTLD_GLOBAL` from Darwin `<dlfcn.h>`, combined at the
/// `dlopen` call sites exactly as in C (`RTLD_NOW|RTLD_GLOBAL`).
pub const RTLD_NOW: c_int = 2;
pub const RTLD_GLOBAL: c_int = 8;

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

// ---- C typedefs (`hostcall.c:233-267`, `:277`), translated literally ------
// In C every ObjC opaque type (`Class`, `SEL`, `Method`, `IMP`, `Ivar`,
// `id`) is spelled `void *`; the Rust aliases keep that spelling so each
// signature is byte-for-byte the C one. `unsigned long` is `c_ulong`,
// `unsigned char` is `c_uchar`, `long` is `c_long` (all LP64 on Darwin).

/// C `tl_selreg_fn`: `void *(*)(const char *)` — `sel_registerName`.
pub type SelRegisterNameFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
/// C `tl_objclass_fn`: `void *(*)(void *)` — used for both
/// `object_getClass` and (in C) `objc_getClass`.
pub type ObjectGetClassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
/// C `tl_getmeth_fn`: `void *(*)(void *, void *)` — used for both
/// `class_getInstanceMethod` and `class_getClassMethod`.
pub type GetMethodFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
/// C `tl_getenc_fn`: `const char *(*)(void *)` — `method_getTypeEncoding`.
pub type MethodGetTypeEncodingFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
/// C `tl_sizealign_fn`:
/// `const char *(*)(const char *, unsigned long *, unsigned long *)` —
/// `NSGetSizeAndAlignment` (CoreFoundation).
pub type NsGetSizeAndAlignmentFn =
    unsafe extern "C" fn(*const c_char, *mut c_ulong, *mut c_ulong) -> *const c_char;
/// C `tl_selname_fn`: `const char *(*)(void *)` — `sel_getName`.
pub type SelGetNameFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
/// C `tl_addmeth_fn`: `int (*)(void *, void *, void *, const char *)` —
/// `class_addMethod` (third argument is the `IMP`, spelled `void *` in C).
pub type ClassAddMethodFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_char) -> c_int;
/// C `tl_addivar_fn`:
/// `int (*)(void *, const char *, unsigned long, unsigned char, const char *)`
/// — `class_addIvar`.
pub type ClassAddIvarFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    c_ulong,
    c_uchar,
    *const c_char,
) -> c_int;
/// C `tl_allocpair_fn`: `void *(*)(void *, const char *, unsigned long)` —
/// `objc_allocateClassPair`.
pub type ObjcAllocateClassPairFn =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_ulong) -> *mut c_void;
/// C `tl_regpair_fn`: `void (*)(void *)` — `objc_registerClassPair`.
pub type ObjcRegisterClassPairFn = unsafe extern "C" fn(*mut c_void);
/// C `tl_createinst_fn`: `void *(*)(void *, unsigned long)` —
/// `class_createInstance`.
pub type ClassCreateInstanceFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> *mut c_void;
/// C `tl_setivar_fn`: `void (*)(void *, void *, void *)` — `object_setIvar`.
pub type ObjectSetIvarFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
/// C `tl_getivar_fn`: `void *(*)(void *, void *)` — `object_getIvar`.
pub type ObjectGetIvarFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
/// C `tl_msgsend_fn`: `long (*)(void *, void *, ...)` — shared by
/// `objc_msgSend` and `objc_msgSend_stret`. Callers re-cast to the
/// concrete signature they need, as in C (see module TODOs).
pub type ObjcMsgSendFn = unsafe extern "C" fn(*mut c_void, *mut c_void, ...) -> c_long;
/// C `tl_getinstsize_fn`: `unsigned long (*)(void *)` —
/// `class_getInstanceSize`.
pub type ClassGetInstanceSizeFn = unsafe extern "C" fn(*mut c_void) -> c_ulong;
/// C `tl_ismeta_fn`: `unsigned char (*)(void *)` — `class_isMetaClass`.
pub type ClassIsMetaClassFn = unsafe extern "C" fn(*mut c_void) -> c_uchar;
/// C `tl_getsuper_fn`: `void *(*)(void *)` — `class_getSuperclass`.
pub type ClassGetSuperclassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

// ---- dlopen handle ----------------------------------------------------------

/// Opaque `dlopen` handle. Stored for the life of the process and never
/// closed or dereferenced — only its nullness is ever inspected — which
/// is what makes sharing it across threads safe. Mirrors C, where `lo`
/// and `cf` are leaked locals whose libraries must stay loaded.
#[derive(Clone, Copy, Debug)]
struct DlHandle(*mut c_void);

// SAFETY: see above — the handle is an opaque, process-lifetime token.
unsafe impl Send for DlHandle {}
// SAFETY: see above — no method dereferences or mutates through it.
unsafe impl Sync for DlHandle {}

// ---- the resolved table -----------------------------------------------------

/// The host Objective-C runtime function table: one `Option` per C
/// `p_*_fn` global (`hostcall.c:238-267`, `:277`), plus the readiness
/// flag (C `objc_rt_ready`). A `None` field is exactly a null C global:
/// either the library never opened, the symbol was absent, or (for
/// `ns_get_size_and_alignment`) CoreFoundation never opened.
///
/// Constructed once by `resolve_objc_rt` and cached in a `OnceLock`;
/// see the module docs for the try-once and partial-table semantics.
#[derive(Clone, Copy, Debug)]
pub struct ObjcRtTable {
    /// C `p_sel_registerName_fn` — `sel_registerName` (libobjc).
    pub sel_register_name: Option<SelRegisterNameFn>,
    /// C `p_object_getClass_fn` — `object_getClass` (libobjc).
    pub object_get_class: Option<ObjectGetClassFn>,
    /// C `p_getinst_fn` — `class_getInstanceMethod` (libobjc).
    pub class_get_instance_method: Option<GetMethodFn>,
    /// C `p_getcls_fn` — `class_getClassMethod` (libobjc). Resolved by
    /// C but *not* part of the readiness condition.
    pub class_get_class_method: Option<GetMethodFn>,
    /// C `p_getenc_fn` — `method_getTypeEncoding` (libobjc).
    pub method_get_type_encoding: Option<MethodGetTypeEncodingFn>,
    /// C `p_sizealign_fn` — `NSGetSizeAndAlignment` (CoreFoundation;
    /// stays `None` if the CoreFoundation `dlopen` fails).
    pub ns_get_size_and_alignment: Option<NsGetSizeAndAlignmentFn>,
    /// C `p_sel_getName_fn` — `sel_getName` (libobjc).
    pub sel_get_name: Option<SelGetNameFn>,
    /// C `p_objc_getClass_fn` — `objc_getClass` (libobjc), typed with
    /// `tl_objclass_fn` in C, i.e. `ObjectGetClassFn` here.
    pub objc_get_class: Option<ObjectGetClassFn>,
    /// C `p_class_addMethod_fn` — `class_addMethod` (libobjc).
    pub class_add_method: Option<ClassAddMethodFn>,
    /// C `p_class_addIvar_fn` — `class_addIvar` (libobjc).
    pub class_add_ivar: Option<ClassAddIvarFn>,
    /// C `p_allocateClassPair_fn` — `objc_allocateClassPair` (libobjc).
    /// Not part of readiness; C consumers null-check it separately
    /// (`hostcall.c:585`).
    pub objc_allocate_class_pair: Option<ObjcAllocateClassPairFn>,
    /// C `p_registerClassPair_fn` — `objc_registerClassPair` (libobjc).
    pub objc_register_class_pair: Option<ObjcRegisterClassPairFn>,
    /// C `p_class_createInstance_fn` — `class_createInstance` (libobjc).
    pub class_create_instance: Option<ClassCreateInstanceFn>,
    /// C `p_object_setIvar_fn` — `object_setIvar` (libobjc).
    pub object_set_ivar: Option<ObjectSetIvarFn>,
    /// C `p_object_getIvar_fn` — `object_getIvar` (libobjc).
    pub object_get_ivar: Option<ObjectGetIvarFn>,
    /// C `p_objc_msgSend_fn` — `objc_msgSend` (libobjc).
    pub objc_msg_send: Option<ObjcMsgSendFn>,
    /// C `p_objc_msgSend_stret_fn` — `objc_msgSend_stret` (libobjc).
    pub objc_msg_send_stret: Option<ObjcMsgSendFn>,
    /// C `p_class_getInstanceSize_fn` — `class_getInstanceSize` (libobjc).
    pub class_get_instance_size: Option<ClassGetInstanceSizeFn>,
    /// C `p_class_isMetaClass_fn` — `class_isMetaClass` (libobjc).
    pub class_is_meta_class: Option<ClassIsMetaClassFn>,
    /// C `p_class_getSuperclass_fn` — `class_getSuperclass` (libobjc).
    pub class_get_superclass: Option<ClassGetSuperclassFn>,

    /// C `objc_rt_ready`: set only when all five readiness symbols
    /// resolved (see `resolve_objc_rt`). Read via `is_ready`.
    ready: bool,
    /// libobjc `dlopen` handle (`lo` in C), kept open for process life.
    libobjc_handle: DlHandle,
    /// CoreFoundation `dlopen` handle (`cf` in C), kept open likewise;
    /// null when that `dlopen` failed.
    core_foundation_handle: DlHandle,
}

impl ObjcRtTable {
    /// C `objc_rt_ready`: true iff `sel_registerName`,
    /// `object_getClass`, `class_getInstanceMethod`,
    /// `method_getTypeEncoding`, and `NSGetSizeAndAlignment` all
    /// resolved. This is the condition `objc_rt_init()` returns; it
    /// says nothing about the other fourteen fields.
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// The libobjc handle from the one resolution attempt (null if the
    /// `dlopen` failed). Opaque; exposed for diagnostics only.
    pub fn libobjc_handle(&self) -> *mut c_void {
        self.libobjc_handle.0
    }

    /// The CoreFoundation handle from the one resolution attempt (null
    /// if the `dlopen` failed). Opaque; exposed for diagnostics only.
    pub fn core_foundation_handle(&self) -> *mut c_void {
        self.core_foundation_handle.0
    }
}

// ---- resolution (port of `objc_rt_init`, `hostcall.c:287-313`) --------------

const LIBOBJC_PATH: &[u8] = b"/usr/lib/libobjc.A.dylib\0";
const COREFOUNDATION_PATH: &[u8] =
    b"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation\0";

/// `dlsym` one symbol and reinterpret the result as the C function
/// pointer type `F`; null becomes `None`, exactly as assigning the
/// `dlsym` result to a C `tl_*_fn` global.
///
/// # Safety
/// `handle` must be a live `dlopen` handle (or otherwise valid for
/// `dlsym`), `name` must be NUL-terminated, and `F` must be a C
/// function-pointer type (same size and alignment as `*mut c_void` on
/// Darwin), which every instantiation below is.
unsafe fn dlsym_fn<F>(handle: *mut c_void, name: &[u8]) -> Option<F> {
    debug_assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*mut c_void>());
    debug_assert_eq!(name.last(), Some(&0), "symbol name must be NUL-terminated");
    // SAFETY: forwarded from this function's contract.
    let addr = unsafe { dlsym(handle, name.as_ptr().cast::<c_char>()) };
    if addr.is_null() {
        None
    } else {
        // SAFETY: `addr` is the address of a symbol with signature `F`
        // in a still-loaded library, and `F` is pointer-sized per the
        // contract above, so copying it out of the raw pointer yields
        // a valid `F`.
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&addr) })
    }
}

/// One resolution attempt, in C order. Runs at most once (inside the
/// `OnceLock`); the returned table — ready or not, full or all-null —
/// is the permanent cached value, matching C's latched
/// `objc_rt_tried` plus its globals retaining whatever resolved.
fn resolve_objc_rt() -> ObjcRtTable {
    let mut table = ObjcRtTable {
        sel_register_name: None,
        object_get_class: None,
        class_get_instance_method: None,
        class_get_class_method: None,
        method_get_type_encoding: None,
        ns_get_size_and_alignment: None,
        sel_get_name: None,
        objc_get_class: None,
        class_add_method: None,
        class_add_ivar: None,
        objc_allocate_class_pair: None,
        objc_register_class_pair: None,
        class_create_instance: None,
        object_set_ivar: None,
        object_get_ivar: None,
        objc_msg_send: None,
        objc_msg_send_stret: None,
        class_get_instance_size: None,
        class_is_meta_class: None,
        class_get_superclass: None,
        ready: false,
        libobjc_handle: DlHandle(std::ptr::null_mut()),
        core_foundation_handle: DlHandle(std::ptr::null_mut()),
    };

    // SAFETY: both paths are static NUL-terminated literals; `dlopen`
    // returning null is handled below exactly as in C. The handles are
    // never closed (see module docs). Symbol names passed to
    // `dlsym_fn` are likewise static NUL-terminated literals resolved
    // against the just-opened handle.
    unsafe {
        let lo = dlopen(
            LIBOBJC_PATH.as_ptr().cast::<c_char>(),
            RTLD_NOW | RTLD_GLOBAL,
        );
        if lo.is_null() {
            // C: `if(!lo) return 0;` — no symbol is attempted, the
            // `tried` latch is already set, and every global stays
            // null. Returning the empty table reproduces that.
            return table;
        }
        table.libobjc_handle = DlHandle(lo);

        table.sel_register_name = dlsym_fn(lo, b"sel_registerName\0");
        table.object_get_class = dlsym_fn(lo, b"object_getClass\0");
        table.class_get_instance_method = dlsym_fn(lo, b"class_getInstanceMethod\0");
        table.class_get_class_method = dlsym_fn(lo, b"class_getClassMethod\0");
        table.method_get_type_encoding = dlsym_fn(lo, b"method_getTypeEncoding\0");

        let cf = dlopen(
            COREFOUNDATION_PATH.as_ptr().cast::<c_char>(),
            RTLD_NOW | RTLD_GLOBAL,
        );
        table.core_foundation_handle = DlHandle(cf);
        if !cf.is_null() {
            // C resolves `NSGetSizeAndAlignment` only when the
            // CoreFoundation `dlopen` succeeded; otherwise the global
            // stays null and readiness below fails.
            table.ns_get_size_and_alignment = dlsym_fn(cf, b"NSGetSizeAndAlignment\0");
        }

        table.sel_get_name = dlsym_fn(lo, b"sel_getName\0");
        table.objc_get_class = dlsym_fn(lo, b"objc_getClass\0");
        table.class_add_method = dlsym_fn(lo, b"class_addMethod\0");
        table.class_add_ivar = dlsym_fn(lo, b"class_addIvar\0");
        table.objc_allocate_class_pair = dlsym_fn(lo, b"objc_allocateClassPair\0");
        table.objc_register_class_pair = dlsym_fn(lo, b"objc_registerClassPair\0");
        table.class_create_instance = dlsym_fn(lo, b"class_createInstance\0");
        table.object_set_ivar = dlsym_fn(lo, b"object_setIvar\0");
        table.object_get_ivar = dlsym_fn(lo, b"object_getIvar\0");
        table.objc_msg_send = dlsym_fn(lo, b"objc_msgSend\0");
        table.objc_msg_send_stret = dlsym_fn(lo, b"objc_msgSend_stret\0");
        table.class_get_instance_size = dlsym_fn(lo, b"class_getInstanceSize\0");
        table.class_is_meta_class = dlsym_fn(lo, b"class_isMetaClass\0");
        table.class_get_superclass = dlsym_fn(lo, b"class_getSuperclass\0");
    }

    // C readiness (`hostcall.c:311`), verbatim — five symbols only:
    //   p_sel_registerName_fn && p_object_getClass_fn && p_getinst_fn
    //   && p_getenc_fn && p_sizealign_fn
    // Note `p_getcls_fn` (`class_getClassMethod`) is deliberately absent.
    table.ready = table.sel_register_name.is_some()
        && table.object_get_class.is_some()
        && table.class_get_instance_method.is_some()
        && table.method_get_type_encoding.is_some()
        && table.ns_get_size_and_alignment.is_some();
    table
}

/// The one cached table (C's `p_*_fn` globals plus `objc_rt_ready`).
/// The first call runs the single resolution attempt; every later call
/// returns the cached table unchanged, ready or not.
static OBJC_RT_TABLE: OnceLock<ObjcRtTable> = OnceLock::new();

/// The resolved Objective-C runtime table, resolving it on first use.
pub fn objc_rt() -> &'static ObjcRtTable {
    OBJC_RT_TABLE.get_or_init(resolve_objc_rt)
}

/// Port of `objc_rt_init()` (`hostcall.c:287-313`): triggers the
/// one-shot resolution on first call and returns whether the runtime
/// is ready (C returns 1/0; Rust `bool`). Later calls return the
/// cached verdict immediately and never retry, exactly as C's
/// `objc_rt_ready`/`objc_rt_tried` latch does.
pub fn objc_rt_init() -> bool {
    objc_rt().is_ready()
}
