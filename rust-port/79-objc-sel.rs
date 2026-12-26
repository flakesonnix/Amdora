//! Slice 79 — ObjC selector handling in `try_msgsend`: reading the guest
//! `SEL` name into `selbuf`, canonicalising it with `sel_registerName`,
//! and the `objc_rt_init` function-pointer table subset that path uses.
//!
//! C sources ported:
//! - `src/hostcall.c:233-242` — the typedefs and file-static function
//!   pointers for the six symbols this path needs:
//!   `tl_selreg_fn`/`p_sel_registerName_fn` (`sel_registerName`),
//!   `tl_objclass_fn`/`p_object_getClass_fn` (`object_getClass`),
//!   `tl_getmeth_fn`/`p_getinst_fn` (`class_getInstanceMethod`) and
//!   `p_getcls_fn` (`class_getClassMethod`),
//!   `tl_getenc_fn`/`p_getenc_fn` (`method_getTypeEncoding`), and
//!   `tl_sizealign_fn`/`p_sizealign_fn` (`NSGetSizeAndAlignment`).
//! - `src/hostcall.c:286-313` — `objc_rt_init()` restricted to those six:
//!   the `objc_rt_ready`/`objc_rt_tried` latch, the two `dlopen` paths
//!   and flag combination, the resolution order, and the readiness
//!   condition at `:311`.
//! - `src/hostcall.c:1123-1133` — the head of `try_msgsend()` up to the
//!   canonical host selector: the `objc_rt_init()` gate (`:1126`),
//!   `selguest = cpu.x[1]` and its null check (`:1128-1129`), the
//!   `selbuf` byte loop over `rd_mem` (`:1130-1131`), canonicalisation
//!   via `p_sel_registerName_fn` (`:1132`), and the null-`hsel` decline
//!   (`:1133`). Everything after that (guest/host dispatch, signature
//!   marshaling) belongs to other slices.
//! - `src/tl.h:54` — the `rd_mem(addr, size)` declaration the loop uses
//!   (definition in `src/memory.c:153-163`, referenced only).
//!
//! Only `std` is used — no external crates; `dlopen`/`dlsym`/`rd_mem`
//! are declared directly below.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - Gate order: `try_msgsend` runs `objc_rt_init()` *before* the
//!   null-`selguest` check and before any `rd_mem` read, and declines
//!   (`false`) if init is not ready. `canonical_host_sel` keeps that
//!   order; the injectable core (`canonicalize_guest_sel`) assumes the
//!   gate already passed, as the C code after `:1126` does.
//! - Try-once latch: C sets `objc_rt_tried = 1` before the first
//!   `dlopen` and never retries, whatever the outcome; a failed libobjc
//!   `dlopen` also means CoreFoundation is never opened and no symbol
//!   is attempted. The `OnceLock` below is the Rust form of that latch
//!   (sequential semantics identical; see TODOs for the one
//!   strengthening). There is no `RTLD_DEFAULT` fallback.
//! - Readiness (`:311`) requires exactly five of the six:
//!   `sel_registerName`, `object_getClass`, `class_getInstanceMethod`,
//!   `method_getTypeEncoding`, `NSGetSizeAndAlignment`.
//!   `class_getClassMethod` (`p_getcls_fn`) is resolved but deliberately
//!   *not* required — do not tighten this. On readiness failure the
//!   pointers that did resolve stay stored, exactly as in C; `!ready`
//!   does not mean "all null".
//! - Resolution order: libobjc `dlopen`, then from it
//!   `sel_registerName`, `object_getClass`, `class_getInstanceMethod`,
//!   `class_getClassMethod`, `method_getTypeEncoding`; then the
//!   CoreFoundation `dlopen` and, only if it returned non-null,
//!   `NSGetSizeAndAlignment` from that handle (otherwise the slot stays
//!   null and readiness fails). Handles are never `dlclose`d in C;
//!   likewise here they stay loaded for process life so the pointers
//!   remain valid.
//! - The `selbuf` loop (`:1130-1131`), byte for byte: a 512-byte buffer,
//!   at most 500 `rd_mem(selguest + i, 1)` reads (address arithmetic is
//!   wrapping `u64`, as in C), each result truncated to its low byte
//!   (`(char)` cast), stored at `selbuf[i]`, stopping at the first NUL
//!   (inclusive). No `in_regions` pre-check and no printable-ASCII
//!   validation — unlike `guest_read_objc_str` elsewhere in
//!   `hostcall.c`, arbitrary non-NUL bytes (controls, high-bit) are
//!   copied verbatim into the selector name. A faulting guest address
//!   keeps C behaviour: `rd_mem` itself exits(139) inside
//!   `memory.c:159`; this port does not catch it.
//! - An empty guest selector (first byte NUL) is still canonicalised:
//!   `sel_registerName("")` is called and only a null result declines.
//!   Likewise a name with no NUL in the first 500 bytes is passed on
//!   truncated (see the zero-fill deviation in TODOs).
//! - After canonicalisation C keeps both values: `selbuf` (the guest
//!   bytes, used for the many `strcmp` comparisons and guest-method
//!   lookups in `try_msgsend`) and `hsel` (the host `SEL`, used for the
//!   host method getters). `CanonicalSel` carries both, mirroring that.
//!
//! Integration TODOs:
//! - Dedupe the runtime table with slice 91 (`91-objc-rt-init.rs`), which
//!   ports the *full* 19-symbol `objc_rt_init` table. This slice's
//!   six-field table, type-alias names and field names are intentionally
//!   identical to 91's for the shared symbols, and the remaining C
//!   `dlsym`s (`sel_getName` at `:297` through `class_getSuperclass` at
//!   `:310`, all between the CoreFoundation block and the readiness
//!   check) are marked `DEFERRED` in `resolve_objc_rt` — at integration
//!   keep exactly one table/`OnceLock` (91's), delete the duplicate
//!   resolution here, and let `canonical_host_sel` take `objc_rt()`
//!   from 91 unchanged.
//! - Wire `canonical_host_sel(cpu.x[1])` into `try_msgsend` at
//!   `hostcall.c:1126-1133`: `None` maps to C's `return false` (decline,
//!   no `pc` write). The `is_stret`/`is_super` computation at
//!   `:1124-1125` precedes the init gate in C but has no SEL effect and
//!   belongs to the dispatch slice.
//! - One strengthening over C, as in slice 91: C's `objc_rt_ready` /
//!   `objc_rt_tried` are unsynchronized plain `int`s, so concurrent
//!   first callers can double-run resolution and race the globals;
//!   `OnceLock` makes it exactly-once. Sequential behaviour is
//!   identical. (A re-entrant call from a `dlopen` initializer would
//!   have been a data race in C and deadlocks here; no such path exists
//!   in the C call graph — `dlopen` of libobjc/CoreFoundation does not
//!   re-enter `try_msgsend`.)
//! - Defensive divergence, only where C would call through a null
//!   pointer: the table accessors below return null when the slot is
//!   `None` instead of calling a null function pointer. This matters
//!   for `class_getClassMethod`, which readiness does not require yet
//!   the C host dispatch (`:1245-1252`) calls unguarded — in C a missing
//!   `class_getClassMethod` crashes there; here it yields a null
//!   `Method` and the caller declines. Everywhere C already null-checks
//!   the pointer first, behaviour is unchanged.
//! - Deviation (unavoidable): C's `selbuf[512]` is uninitialised except
//!   `selbuf[0] = 0` and the per-iteration `selbuf[511] = 0`, so a name
//!   with no NUL in the first 500 bytes continues into uninitialised
//!   stack bytes `500..510` (termination is still guaranteed by byte
//!   511). Rust zero-fills the buffer, so such a name truncates
//!   deterministically at exactly 500 bytes. Only reachable for
//!   selector names >= 500 bytes, which do not occur in practice.
//! - `rd_mem` stays C-owned (`memory.c`); the extern declaration below
//!   is this slice's own copy — dedupe with the memory slices (01/54/56)
//!   at integration.

use std::os::raw::{c_char, c_int, c_ulong, c_void};
use std::ptr;
use std::sync::OnceLock;

/// `RTLD_NOW` / `RTLD_GLOBAL` from Darwin `<dlfcn.h>`, combined at the
/// `dlopen` call sites exactly as in C (`RTLD_NOW|RTLD_GLOBAL`).
pub const RTLD_NOW: c_int = 2;
pub const RTLD_GLOBAL: c_int = 8;

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    /// `src/tl.h:54` (`memory.c:153`): read `size` (1, 2, 4 or 8) bytes
    /// of guest memory as a zero-extended `u64`. Exits the process on an
    /// unrecoverable fault; see module docs.
    fn rd_mem(addr: u64, size: c_int) -> u64;
}

// ---- C typedefs (`hostcall.c:233-237`), translated literally -------------
// In C every ObjC opaque type (`SEL`, `Class`, `Method`, `id`) is spelled
// `void *`; the Rust aliases keep that spelling so each signature is
// byte-for-byte the C one. `unsigned long` is `c_ulong` (LP64 on Darwin).

/// C `tl_selreg_fn`: `void *(*)(const char *)` — `sel_registerName`.
pub type SelRegisterNameFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
/// C `tl_objclass_fn`: `void *(*)(void *)` — `object_getClass`.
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

// ---- dlopen handle --------------------------------------------------------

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

// ---- the resolved table (six-symbol subset) -------------------------------

/// The host Objective-C runtime function table, restricted to the six
/// symbols `try_msgsend`'s SEL/signature path uses (`hostcall.c:238-242`).
/// A `None` field is exactly a null C global: libobjc never opened, the
/// symbol was absent, or (for `ns_get_size_and_alignment`) CoreFoundation
/// never opened. Field and type names match slice 91's full table for the
/// shared symbols so the two merge mechanically — see TODOs.
#[derive(Clone, Copy, Debug)]
pub struct ObjcRtTable {
    /// C `p_sel_registerName_fn` — `sel_registerName` (libobjc).
    pub sel_register_name: Option<SelRegisterNameFn>,
    /// C `p_object_getClass_fn` — `object_getClass` (libobjc).
    pub object_get_class: Option<ObjectGetClassFn>,
    /// C `p_getinst_fn` — `class_getInstanceMethod` (libobjc).
    pub class_get_instance_method: Option<GetMethodFn>,
    /// C `p_getcls_fn` — `class_getClassMethod` (libobjc). Resolved by
    /// C but *not* part of readiness (see `readiness_satisfied`).
    pub class_get_class_method: Option<GetMethodFn>,
    /// C `p_getenc_fn` — `method_getTypeEncoding` (libobjc).
    pub method_get_type_encoding: Option<MethodGetTypeEncodingFn>,
    /// C `p_sizealign_fn` — `NSGetSizeAndAlignment` (CoreFoundation;
    /// stays `None` if the CoreFoundation `dlopen` fails).
    pub ns_get_size_and_alignment: Option<NsGetSizeAndAlignmentFn>,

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
    /// All-null table (process-start state of the C globals).
    pub const fn empty() -> Self {
        Self {
            sel_register_name: None,
            object_get_class: None,
            class_get_instance_method: None,
            class_get_class_method: None,
            method_get_type_encoding: None,
            ns_get_size_and_alignment: None,
            ready: false,
            libobjc_handle: DlHandle(ptr::null_mut()),
            core_foundation_handle: DlHandle(ptr::null_mut()),
        }
    }

    /// C `objc_rt_ready`: true iff `sel_registerName`, `object_getClass`,
    /// `class_getInstanceMethod`, `method_getTypeEncoding`, and
    /// `NSGetSizeAndAlignment` all resolved. This is what
    /// `objc_rt_init()` returns; it says nothing about
    /// `class_get_class_method`.
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// The libobjc handle from the one resolution attempt (null if the
    /// `dlopen` failed). Opaque; diagnostics only.
    pub fn libobjc_handle(&self) -> *mut c_void {
        self.libobjc_handle.0
    }

    /// The CoreFoundation handle from the one resolution attempt (null
    /// if the `dlopen` failed). Opaque; diagnostics only.
    pub fn core_foundation_handle(&self) -> *mut c_void {
        self.core_foundation_handle.0
    }

    // -- typed accessors -----------------------------------------------------
    // Each returns null/None-valued result when its slot is `None`
    // instead of calling through a null pointer (see TODOs: defensive
    // divergence only where C would crash). Callers in C that check the
    // `p_*_fn` global before calling observe identical behaviour.

    /// `sel_registerName(name)`; null if unresolved. Canonicalises a
    /// selector-name C string into the host runtime's `SEL`.
    pub fn register_name(&self, name: *const c_char) -> *mut c_void {
        match self.sel_register_name {
            // SAFETY: caller guarantees `name` is a NUL-terminated string
            // valid for the call, as at every C call site.
            Some(f) => unsafe { f(name) },
            None => ptr::null_mut(),
        }
    }

    /// `object_getClass(obj)`; null if unresolved.
    pub fn class_of(&self, obj: *mut c_void) -> *mut c_void {
        match self.object_get_class {
            // SAFETY: `obj` is an opaque ObjC pointer, as in C.
            Some(f) => unsafe { f(obj) },
            None => ptr::null_mut(),
        }
    }

    /// `class_getInstanceMethod(cls, sel)`; null if unresolved or no
    /// such instance method exists.
    pub fn instance_method(&self, cls: *mut c_void, sel: *mut c_void) -> *mut c_void {
        match self.class_get_instance_method {
            // SAFETY: `cls`/`sel` are opaque ObjC pointers, as in C.
            Some(f) => unsafe { f(cls, sel) },
            None => ptr::null_mut(),
        }
    }

    /// `class_getClassMethod(cls, sel)`; null if unresolved (possible
    /// even when ready — readiness does not require it) or no such
    /// class method exists.
    pub fn class_method(&self, cls: *mut c_void, sel: *mut c_void) -> *mut c_void {
        match self.class_get_class_method {
            // SAFETY: `cls`/`sel` are opaque ObjC pointers, as in C.
            Some(f) => unsafe { f(cls, sel) },
            None => ptr::null_mut(),
        }
    }

    /// `method_getTypeEncoding(meth)`; null if unresolved or `meth` is
    /// null/invalid per libobjc.
    pub fn method_type_encoding(&self, meth: *mut c_void) -> *const c_char {
        match self.method_get_type_encoding {
            // SAFETY: `meth` is an opaque ObjC `Method` pointer, as in C.
            Some(f) => unsafe { f(meth) },
            None => ptr::null(),
        }
    }

    /// `NSGetSizeAndAlignment(type, sizep, alignp)`; null if unresolved.
    /// `sizep`/`alignp` may be null exactly when the C caller passes
    /// `NULL` for them.
    pub fn size_and_alignment(
        &self,
        ty: *const c_char,
        size: *mut c_ulong,
        align: *mut c_ulong,
    ) -> *const c_char {
        match self.ns_get_size_and_alignment {
            // SAFETY: arguments are as at the C call sites; the output
            // pointers are either null or valid for `c_ulong` writes.
            Some(f) => unsafe { f(ty, size, align) },
            None => ptr::null(),
        }
    }
}

/// The readiness condition of `objc_rt_init` (`hostcall.c:311`), verbatim:
/// five of the six slots present. `class_get_class_method` is deliberately
/// absent — a missing `class_getClassMethod` still counts as ready.
pub fn readiness_satisfied(table: &ObjcRtTable) -> bool {
    table.sel_register_name.is_some()
        && table.object_get_class.is_some()
        && table.class_get_instance_method.is_some()
        && table.method_get_type_encoding.is_some()
        && table.ns_get_size_and_alignment.is_some()
}

// ---- resolution (port of the six-symbol subset of `objc_rt_init`) ---------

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
        Some(unsafe { std::mem::transmute_copy(&addr) })
    }
}

/// One resolution attempt, in C order. Runs at most once (inside the
/// `OnceLock`); the returned table — ready or not, full or all-null —
/// is the permanent cached value, matching C's latched `objc_rt_tried`
/// plus its globals retaining whatever resolved.
fn resolve_objc_rt() -> ObjcRtTable {
    let mut table = ObjcRtTable::empty();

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
            // `tried` latch is already set, every global stays null,
            // and CoreFoundation is never opened.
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

        // DEFERRED (slice 91 / other slices): C here resolves
        // `sel_getName`, `objc_getClass`, `class_addMethod`,
        // `class_addIvar`, `objc_allocateClassPair`,
        // `objc_registerClassPair`, `class_createInstance`,
        // `object_setIvar`, `object_getIvar`, `objc_msgSend`,
        // `objc_msgSend_stret`, `class_getInstanceSize`,
        // `class_isMetaClass`, `class_getSuperclass` from `lo`
        // (`hostcall.c:297-310`) before the readiness check. They are
        // not part of this slice; at integration they join this same
        // one-shot pass (see TODOs).
    }

    // C readiness (`hostcall.c:311`), verbatim — five symbols only.
    table.ready = readiness_satisfied(&table);
    table
}

/// The one cached table (C's six `p_*_fn` globals plus `objc_rt_ready`).
/// The first call runs the single resolution attempt; every later call
/// returns the cached table unchanged, ready or not.
static OBJC_RT_TABLE: OnceLock<ObjcRtTable> = OnceLock::new();

/// The resolved Objective-C runtime table (six-symbol subset), resolving
/// it on first use.
pub fn objc_rt() -> &'static ObjcRtTable {
    OBJC_RT_TABLE.get_or_init(resolve_objc_rt)
}

/// Port of `objc_rt_init()` (`hostcall.c:287-313`, six-symbol subset):
/// triggers the one-shot resolution on first call and returns readiness
/// (C returns 1/0; Rust `bool`). Later calls return the cached verdict
/// immediately and never retry, exactly as C's
/// `objc_rt_ready`/`objc_rt_tried` latch does.
pub fn objc_rt_init() -> bool {
    objc_rt().is_ready()
}

// ---- guest SEL name read (`selbuf` loop, `hostcall.c:1128-1131`) ----------

/// Size of C's `char selbuf[512]`.
pub const SELBUF_SIZE: usize = 512;
/// The C loop bound: `for (int i = 0; i < 500; i++)` — at most 500 guest
/// bytes are read, however long the guest string is.
pub const SELBUF_MAX_READ: usize = 500;

/// Read the guest selector name at `selguest` into a fresh `selbuf`,
/// exactly as `hostcall.c:1130-1131`:
///
/// ```c
/// char selbuf[512]; selbuf[0] = 0;
/// for (int i = 0; i < 500; i++) {
///     char c = (char)rd_mem(selguest + (uint64_t)i, 1);
///     selbuf[i] = c; if (!c) break; selbuf[511] = 0;
/// }
/// ```
///
/// Returns `None` iff `selguest == 0` (C's `if (!selguest) return false;`
/// at `:1129`) — in that case `rd_mem` is never called. Otherwise the
/// buffer is returned with a NUL at or before index 500: at the guest
/// string's terminator if one occurs within the first 500 bytes, else
/// at index 500 (C leaves `500..510` uninitialised there; see TODOs).
/// Bytes are copied verbatim, truncated to the low byte of each
/// `rd_mem(.., 1)` result, with no validation.
/// `rd_mem` is the C guest-memory reader (`tl.h:54`); it is a parameter
/// so the loop can be exercised without the C registry.
pub fn read_selbuf<R>(selguest: u64, mut rd_mem: R) -> Option<[u8; SELBUF_SIZE]>
where
    R: FnMut(u64, c_int) -> u64,
{
    if selguest == 0 {
        return None;
    }
    // Zero-filled: C initialises only [0] (and [511] per iteration);
    // the deterministic difference is documented in the module TODOs.
    let mut selbuf = [0u8; SELBUF_SIZE];
    for i in 0..SELBUF_MAX_READ {
        let c = rd_mem(selguest.wrapping_add(i as u64), 1) as u8;
        selbuf[i] = c;
        if c == 0 {
            break;
        }
        selbuf[SELBUF_SIZE - 1] = 0;
    }
    Some(selbuf)
}

/// The result of canonicalising a guest selector: both halves C keeps
/// after `hostcall.c:1132` — `selbuf`, the guest name bytes used for the
/// `strcmp`/guest-lookup dispatch that follows, and `host_sel`, the
/// host runtime's canonical `SEL` (`hsel`, an opaque pointer) used for
/// the host method getters.
#[derive(Clone, Copy, Debug)]
pub struct CanonicalSel {
    /// C `char selbuf[512]` as read from guest memory.
    pub selbuf: [u8; SELBUF_SIZE],
    /// C `void *hsel = p_sel_registerName_fn(selbuf);` — non-null.
    pub host_sel: *mut c_void,
}

impl CanonicalSel {
    /// The selector name bytes, up to (not including) the first NUL —
    /// the string C's `strcmp(selbuf, ...)` comparisons see.
    pub fn name_bytes(&self) -> &[u8] {
        let end = self.selbuf.iter().position(|&b| b == 0).unwrap_or(SELBUF_SIZE);
        &self.selbuf[..end]
    }

    /// `selbuf` as a NUL-terminated C string pointer, the form passed
    /// to `sel_registerName` at `hostcall.c:1132`. Always terminated:
    /// `read_selbuf` guarantees a NUL at or before index 500.
    pub fn name_ptr(&self) -> *const c_char {
        self.selbuf.as_ptr().cast::<c_char>()
    }
}

/// Canonicalise an already-read `selbuf` through the table's
/// `sel_register_name` (`hostcall.c:1132-1133`): `None` if the slot is
/// unresolved (unreachable after a successful `objc_rt_init()`, whose
/// readiness requires it) or if `sel_registerName` returns null —
/// both are C's `if (!hsel) return false;`.
pub fn canonicalize_selbuf(selbuf: [u8; SELBUF_SIZE], table: &ObjcRtTable) -> Option<CanonicalSel> {
    let host_sel = table.register_name(selbuf.as_ptr().cast::<c_char>());
    if host_sel.is_null() {
        return None;
    }
    Some(CanonicalSel { selbuf, host_sel })
}

/// Read + canonicalise in one step: `read_selbuf` then
/// `canonicalize_selbuf`. A null `selguest` reads nothing and registers
/// nothing. Precondition (as after `hostcall.c:1126`): the caller has
/// already passed the `objc_rt_init()` gate — this core deliberately
/// does not re-check readiness, mirroring the C code below the gate.
pub fn canonicalize_guest_sel<R>(
    selguest: u64,
    table: &ObjcRtTable,
    rd_mem: R,
) -> Option<CanonicalSel>
where
    R: FnMut(u64, c_int) -> u64,
{
    let selbuf = read_selbuf(selguest, rd_mem)?;
    canonicalize_selbuf(selbuf, table)
}

/// `try_msgsend`'s SEL head (`hostcall.c:1126-1133`) against the global
/// table and the real C `rd_mem`: `objc_rt_init()` gate first, then the
/// null-`selguest` check inside the read, then canonicalisation.
/// `None` maps to C's `return false` (decline; `cpu.pc` untouched).
pub fn canonical_host_sel(selguest: u64) -> Option<CanonicalSel> {
    if !objc_rt_init() {
        return None;
    }
    canonicalize_guest_sel(selguest, objc_rt(), |addr, size| unsafe {
        rd_mem(addr, size)
    })
}

// ---- tests ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::ffi::CStr;

    // Fake host-runtime entry points with fixed, recognisable results.
    unsafe extern "C" fn fake_register(name: *const c_char) -> *mut c_void {
        let bytes = unsafe { CStr::from_ptr(name) }.to_bytes();
        if bytes == b"alloc" {
            0x1111usize as *mut c_void
        } else if bytes == b"bad" {
            ptr::null_mut()
        } else {
            name.cast::<c_void>().cast_mut()
        }
    }

    unsafe extern "C" fn fake_obj(_o: *mut c_void) -> *mut c_void {
        ptr::null_mut()
    }

    unsafe extern "C" fn fake_meth(_a: *mut c_void, _b: *mut c_void) -> *mut c_void {
        ptr::null_mut()
    }

    unsafe extern "C" fn fake_enc(_m: *mut c_void) -> *const c_char {
        ptr::null()
    }

    unsafe extern "C" fn fake_sa(
        _t: *const c_char,
        _s: *mut c_ulong,
        _a: *mut c_ulong,
    ) -> *const c_char {
        ptr::null()
    }

    fn ready_table() -> ObjcRtTable {
        let mut t = ObjcRtTable::empty();
        t.sel_register_name = Some(fake_register);
        t.object_get_class = Some(fake_obj);
        t.class_get_instance_method = Some(fake_meth);
        t.class_get_class_method = Some(fake_meth);
        t.method_get_type_encoding = Some(fake_enc);
        t.ns_get_size_and_alignment = Some(fake_sa);
        t
    }

    const BASE: u64 = 0x1000;

    #[test]
    fn readiness_requires_five_and_not_class_getter() {
        // C :311 — `class_getClassMethod` missing still counts ready.
        let mut t = ready_table();
        assert!(readiness_satisfied(&t));
        t.class_get_class_method = None;
        assert!(readiness_satisfied(&t), "p_getcls_fn is not in C's readiness condition");

        // Each of the five required slots is individually necessary.
        let mut t = ready_table();
        t.sel_register_name = None;
        assert!(!readiness_satisfied(&t));
        let mut t = ready_table();
        t.object_get_class = None;
        assert!(!readiness_satisfied(&t));
        let mut t = ready_table();
        t.class_get_instance_method = None;
        assert!(!readiness_satisfied(&t));
        let mut t = ready_table();
        t.method_get_type_encoding = None;
        assert!(!readiness_satisfied(&t));
        let mut t = ready_table();
        t.ns_get_size_and_alignment = None;
        assert!(!readiness_satisfied(&t));

        assert!(!readiness_satisfied(&ObjcRtTable::empty()));
        assert!(!ObjcRtTable::empty().is_ready());
    }

    #[test]
    fn selbuf_reads_verbatim_until_nul_and_stops() {
        // High-bit/control bytes are copied verbatim (no validation),
        // and bytes after the NUL are never read.
        let mem: Vec<u8> = b"a\x80\x01alloc\x00trailing".to_vec();
        let reads = Cell::new(0usize);
        let rd = |addr: u64, size: c_int| {
            assert_eq!(size, 1);
            reads.set(reads.get() + 1);
            mem[(addr - BASE) as usize] as u64
        };
        let selbuf = read_selbuf(BASE, rd).unwrap();
        let cs = CanonicalSel { selbuf, host_sel: ptr::null_mut() };
        assert_eq!(cs.name_bytes(), &b"a\x80\x01alloc"[..]);
        assert_eq!(reads.get(), 9, "stops at the NUL, inclusive");
    }

    #[test]
    fn selbuf_null_guest_reads_nothing() {
        let reads = Cell::new(0usize);
        let rd = |_addr: u64, _size: c_int| {
            reads.set(reads.get() + 1);
            0
        };
        assert!(read_selbuf(0, rd).is_none());
        assert_eq!(reads.get(), 0);
    }

    #[test]
    fn selbuf_truncates_at_500_without_nul() {
        let mut mem = vec![b'a'; 600];
        mem.push(0);
        let reads = Cell::new(0usize);
        let rd = |addr: u64, _size: c_int| {
            reads.set(reads.get() + 1);
            mem[(addr - BASE) as usize] as u64
        };
        let selbuf = read_selbuf(BASE, rd).unwrap();
        let cs = CanonicalSel { selbuf, host_sel: ptr::null_mut() };
        assert_eq!(reads.get(), SELBUF_MAX_READ);
        assert_eq!(cs.name_bytes().len(), SELBUF_MAX_READ);
        assert!(cs.name_bytes().iter().all(|&b| b == b'a'));
        assert_eq!(cs.selbuf[SELBUF_MAX_READ], 0, "deterministic truncation (see TODOs)");
    }

    #[test]
    fn canonicalize_ok_null_result_and_missing_slot() {
        let t = ready_table();
        let mem: Vec<u8> = b"alloc\x00".to_vec();
        let rd = |addr: u64, _size: c_int| mem[(addr - BASE) as usize] as u64;
        let cs = canonicalize_guest_sel(BASE, &t, rd).unwrap();
        assert_eq!(cs.host_sel as usize, 0x1111);
        assert_eq!(cs.name_bytes(), &b"alloc"[..]);

        // sel_registerName returning null declines, as C :1133.
        let mem: Vec<u8> = b"bad\x00".to_vec();
        let rd = |addr: u64, _size: c_int| mem[(addr - BASE) as usize] as u64;
        assert!(canonicalize_guest_sel(BASE, &t, rd).is_none());

        // Unresolved slot declines without calling through null.
        let empty = ObjcRtTable::empty();
        let mem: Vec<u8> = b"alloc\x00".to_vec();
        let rd = |addr: u64, _size: c_int| mem[(addr - BASE) as usize] as u64;
        assert!(canonicalize_guest_sel(BASE, &empty, rd).is_none());
    }

    #[test]
    fn empty_selector_is_canonicalised_after_one_read() {
        let t = ready_table();
        let mem: Vec<u8> = b"\x00more".to_vec();
        let reads = Cell::new(0usize);
        let rd = |addr: u64, _size: c_int| {
            reads.set(reads.get() + 1);
            mem[(addr - BASE) as usize] as u64
        };
        let cs = canonicalize_guest_sel(BASE, &t, rd).unwrap();
        assert_eq!(reads.get(), 1);
        assert_eq!(cs.name_bytes(), &b""[..]);
        assert!(!cs.host_sel.is_null(), "fake registers \"\" as the name pointer itself");
    }

    #[test]
    fn canonicalize_null_guest_never_registers() {
        let t = ready_table();
        let rd = |_addr: u64, _size: c_int| -> u64 {
            panic!("rd_mem must not be called for a null selguest")
        };
        assert!(canonicalize_guest_sel(0, &t, rd).is_none());
    }
}
