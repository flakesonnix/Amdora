//! Slice 85 — host proxy objects for guest instances: `NSInvocation`
//! forwarding from host AppKit/Foundation code back into guest IMPs.
//!
//! C sources ported (all in `src/hostcall.c`):
//! - `:766-768` — `host_msg_id` / `host_msg_long` / `host_msg_cstr`: the
//!   concrete-signature re-casts of the variadic `objc_msgSend` pointer
//!   (`p_objc_msgSend_fn`, `:261`) that every host call below goes through.
//! - `:769-772` — `tl_proxy_guest_obj`: recover the guest object stored in
//!   the proxy's `tl_guest` ivar (`tl_proxy_ivar`, `:512`).
//! - `:773-779` — `tl_resolve_guest_for_proxy`: mirror-instance vs plain
//!   proxy-instance resolution of (guest object, guest klass).
//! - `:781-793` — `tl_proxy_methodSignature` (the IMP registered as
//!   `methodSignatureForSelector:`, `@@:@`, at `:536`) — note the selector
//!   literal is `signatureWithObjCTypes:` (the real Foundation API), *not*
//!   the misremembered `signatureWithObjCTyping:`; C has the correct
//!   spelling at `:792` and it is preserved verbatim here.
//! - `:794` — `tl_proxy_conforms` (`conformsToProtocol:`, `B@:@`).
//! - `:795-801` — `tl_proxy_isKindOfClass` (`isKindOfClass:`, `B@:@`).
//! - `:802-898` — `tl_proxy_forwardInvocation` (`forwardInvocation:`,
//!   `v@:@`): `NSInvocation` argument extraction via host `objc_msgSend`,
//!   per-type marshaling into guest GP/FP/stack slots, the
//!   `guest_call_imp_regs` call, and `setReturnValue:` placement.
//! - `:268-276` — `tl_class_is_kind`, needed by `isKindOfClass:` (guest
//!   chain, then host-superclass continuation).
//! - `:314-349` — `objc_skip_quals` / `objc_skip_digits` / `objc_type_end`
//!   and `ObjCType` + `objc_classify`, needed locally to walk the guest
//!   type encoding. (The encoding slice owns the canonical copies; see
//!   TODOs.)
//!
//! Referenced only (injected through [`ProxyDeps`], not ported here):
//! - `guest_lookup_method2` (`:438-458`) — guest method-list scan.
//! - `guest_call_imp_regs` (`:465-501`, slice 77) — the guest IMP call.
//!   C leaves the post-call `cpu.x[0..2]` / `cpu.v[0..2]` in the restored
//!   global CPU; here the injected callback returns them as
//!   [`GuestCallOutcome`].
//! - `tl_guest_klass_of_class` (`:553-556`) — mirror-table lookup.
//! - The `p_*_fn` host-runtime globals (`:233-267`, `:277`) — slice 91's
//!   `ObjcRtTable`; this slice carries the identical subset it uses.
//! - `rd_mem` / `in_regions` (`src/tl.h:53-54`, memory slices).
//!
//! Only `std` is used — no external crates; `malloc`/`calloc`/`free`/
//! `getenv` are declared directly below.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - Both forward paths resolve the guest first and decline (null) on a
//!   null guest, a missing `sel_getName`, a null selector name, a failed
//!   lookup, or a null IMP. The lookup is always
//!   `guest_lookup_method2(klass, klass, class_method = 0, selname)` —
//!   instance side only, even when the receiver is a mirror *class*
//!   object (mirror class methods go through the trampoline slice).
//! - `tl_resolve_guest_for_proxy` has two shapes: a mirror instance
//!   (its host class is in the mirror table) resolves to
//!   `(self, guest_klass)`; anything else unwraps the `tl_guest` ivar and
//!   reads the guest object's isa (`rd_mem(guest, 8)`) as its klass, or
//!   klass 0 when there is no guest object.
//! - `conformsToProtocol:` answers 1 unconditionally — self, cmd and
//!   protocol are all ignored, including nulls.
//! - `isKindOfClass:` declines to 0 when resolution yields no guest
//!   object; otherwise it runs the single mixed-domain walk of
//!   `tl_class_is_kind`: guest superclass pointers (`rd_mem(k+8,8)`)
//!   while `in_regions(k, 40)`, then host `class_getSuperclass` once the
//!   pointer leaves guest regions, equality tested against either
//!   domain's representation, 256 hops then silent false. (Assembly
//!   fixes this as plan item B4; the slice preserves C — see TODOs.)
//! - `forwardInvocation:` argument marshaling, in C order: `gp[0] = guest`,
//!   `gp[1] = sel` (the host SEL returned by `[inv selector]`, *not* the
//!   guest selector slot), then one `getArgument:atIndex:` extraction per
//!   declared argument starting at index 2, bounded by
//!   `[sig numberOfArguments]`. HFA structs go to FP regs (float HFAs in
//!   16-byte pieces, double HFAs one 8-byte leaf per reg) or spill to the
//!   stack window when the FP regs are exhausted; scalar FP to FP regs /
//!   stack; structs over 16 bytes by invisible reference (a fresh
//!   `malloc(min(size,512))` copy whose pointer is passed in a GP slot —
//!   and *leaked*: C never frees it, `:849-853`); small structs in
//!   GP slots; everything else one GP slot. Every overflow path copies
//!   into the 512-byte stack window only if it fits whole, else the
//!   argument is dropped. The loop stops at the first `.` (varargs
//!   marker) with **no** varargs tail copy — unlike the trampoline
//!   handler (`:1076-1083`), remaining variadic GP/FP/stack slots are
//!   simply not forwarded. Preserved; see TODOs.
//! - Return placement (`setReturnValue:`), only when the return type is
//!   not `v` and the invocation's signature is non-null: HFA ≤ 16 bytes
//!   packs FP leaves back (float: the full 128 bits of `v0`; double: one
//!   leaf per register, at most 2); any struct > 16 bytes copies from the
//!   `calloc(1,512)` sret buffer — which is only allocated for *non-HFA*
//!   structs (`:874`), so an HFA struct > 16 bytes returns zeroes
//!   (preserved quirk); other structs come from `x0`/`x1`; scalar `f`/`d`
//!   from `v0`; everything else from `x0`. The sret buffer is freed after
//!   `setReturnValue:` and before the trace line, as in C.
//! - The guest call's `int` result is ignored by C (`:875`); only the
//!   surviving registers matter. `forwardInvocation:` itself always
//!   returns null (it is a `void` IMP), including on lookup failure.
//! - All buffers are C's fixed sizes: the 512-byte `getArgument:` scratch
//!   (a >512-byte argument overflows it in C exactly as here — see TODOs),
//!   the 512-byte stack window / return buffer, the 255-byte truncated
//!   return-type copy, and the 256-byte guest type buffer.
//! - Traces: `TL_TRACE_DL` *presence* (even empty) enables the two
//!   `fprintf(stderr, ...)` lines, at `:811` (no guest IMP) and `:896`
//!   (done).
//!
//! Integration TODOs:
//! - Supply [`ProxyDeps`] from slice 91's table (subset fields are named
//!   and typed identically so the merge is mechanical), the mirror slice's
//!   `tl_guest_klass_of_class`, the guest-lookup slice's
//!   `guest_lookup_method2`, and an adapter over slice 77's
//!   `guest_call_imp_regs` that reads back `cpu.x[0..2]` / `cpu.v[0..2]`
//!   into [`GuestCallOutcome`] (`Option<&[u8]>` stack form: pass
//!   `Some(&stackbytes[..nsb])`; C's ignored `int` return becomes
//!   `outcome`'s existence). Wire the four IMPs into
//!   `tl_proxy_ensure_class` / `tl_mirror_class_for` registration
//!   (mirror slice, `:519-542`, `:614-617`) — those call sites are not
//!   ported here.
//! - Dedupe the local [`ObjcRtSubset`] with slice 91's `ObjcRtTable`, and
//!   [`ObjCType`] / `objc_classify` / the skip helpers with the encoding
//!   slice (`hostcall.c:314-353`); every slice carries its own copies
//!   until assembly.
//! - B4 (integration plan §5): split `tl_class_is_kind` into guest and
//!   host walks joined at `tl_mirror_guest_super` instead of the single
//!   mixed-domain loop ported here. Do it at assembly, not in this slice.
//! - Varargs: verify against the C behaviour (break at `.`, no tail) on
//!   the MiniApp smoke before considering a trampoline-style tail copy;
//!   host `NSInvocation`s of variadic selectors are the only exerciser.
//! - The 512-byte `getArgument:` buffer is a latent C overflow for
//!   arguments larger than 512 bytes (host `NSInvocation` copies the
//!   full argument size). Preserved; consider sizing from
//!   `objc_classify`'s size at assembly and fixing loudly.
//! - The large-struct argument `malloc` leak (`:849`) is preserved: the
//!   guest may retain the pointer past the call, so freeing would need
//!   an ownership decision (arena vs leak) at integration.
//! - Defensive divergence, only where C would call through a null
//!   pointer: a missing `objc_msgSend` / `sel_registerName` /
//!   `NSGetSizeAndAlignment` / `objc_getClass` / `object_getClass` /
//!   `object_getIvar` yields null/0 (and size 0 in `objc_classify`)
//!   instead of a null-function-pointer call; a null SEL is not passed
//!   to `sel_getName`/`objc_msgSend`. Everywhere C already null-checks
//!   the pointer first, behaviour is unchanged. (Nil *receivers* are
//!   still messaged, matching C's reliance on `objc_msgSend` nil-safety
//!   for a null `sig`.)
//! - `NSGetSizeAndAlignment` and `signatureWithObjCTypes:` take a fresh
//!   `CString` copy of the type bytes here (slice signature works on
//!   `&[u8]`); at integration these could pass pointers into the
//!   256-byte type buffer directly. The per-argument
//!   `getArgument:atIndex:` selector registration is repeated per
//!   argument exactly as in C (canonical SELs make this cheap).

use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CString};
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (buffer sizes preserved from the C)
// ---------------------------------------------------------------------------

/// Guest type-encoding buffer: `char types[256]` (`GuestMethodInfo`, `:408`).
pub const GUEST_TYPES_BUF_SIZE: usize = 256;
/// `getArgument:` scratch, outgoing stack window and return buffer are
/// all 512 bytes in C (`:824-825,835,877`).
pub const PROXY_BUF_SIZE: usize = 512;
/// GP/FP register counts modelled by the marshaling arrays (`:823`).
pub const PROXY_GP_COUNT: usize = 8;
pub const PROXY_FP_COUNT: usize = 8;
/// `tl_class_is_kind` hop cap (`:269`).
pub const CLASS_IS_KIND_MAX_HOPS: usize = 256;

extern "C" {
    /// libc `malloc` — large-struct argument copies (`:849`; leaked, as in C).
    fn malloc(size: usize) -> *mut c_void;
    /// libc `calloc` — the sret buffer (`:874`).
    fn calloc(nmemb: usize, size: usize) -> *mut c_void;
    /// libc `free` — the sret buffer (`:895`).
    fn free(ptr: *mut c_void);
    /// libc `getenv` — `TL_TRACE_DL` presence check (`:811,896`).
    fn getenv(name: *const c_char) -> *mut c_char;
}

/// `getenv(name) != NULL` presence check, as in C (empty-but-set counts).
fn env_present(name: &[u8]) -> bool {
    // SAFETY: `name` is a static `"...\0"` literal at every call site.
    !unsafe { getenv(name.as_ptr() as *const c_char) }.is_null()
}

/// The `TL_TRACE_DL` trace gate (`:811,896`).
fn trace_dl() -> bool {
    env_present(b"TL_TRACE_DL\0")
}

// ---------------------------------------------------------------------------
// Host runtime function table (subset of slice 91's `ObjcRtTable`)
// ---------------------------------------------------------------------------
//
// C typedefs (`hostcall.c:233-267`, `:277`) for exactly the symbols this
// slice calls. Names and spellings match slice 91 so the subset merges
// into its table unchanged (see TODOs). Every ObjC opaque type is spelled
// `*mut c_void`, as in C. `objc_msgSend` is stored as the variadic
// `ObjcMsgSendFn` and re-cast per call site, exactly as C re-casts
// `p_objc_msgSend_fn` (`:766-768,828,892`).

/// C `tl_selreg_fn`: `void *(*)(const char *)` — `sel_registerName`.
pub type SelRegisterNameFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
/// C `tl_objclass_fn`: `void *(*)(void *)` — `object_getClass` and, in the
/// C spelling, `objc_getClass` (its `const char *` argument passes through
/// the `void *` parameter, pointer-sized either way).
pub type ObjectGetClassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
/// C `tl_selname_fn`: `const char *(*)(void *)` — `sel_getName`.
pub type SelGetNameFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
/// C `tl_sizealign_fn`:
/// `const char *(*)(const char *, unsigned long *, unsigned long *)` —
/// `NSGetSizeAndAlignment` (CoreFoundation).
pub type NsGetSizeAndAlignmentFn =
    unsafe extern "C" fn(*const c_char, *mut c_ulong, *mut c_ulong) -> *const c_char;
/// C `tl_getivar_fn`: `void *(*)(void *, void *)` — `object_getIvar`.
pub type ObjectGetIvarFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
/// C `tl_msgsend_fn`: `long (*)(void *, void *, ...)` — `objc_msgSend`.
/// Callers re-cast to the concrete signature they need, as in C.
pub type ObjcMsgSendFn = unsafe extern "C" fn(*mut c_void, *mut c_void, ...) -> c_long;
/// C `tl_getsuper_fn`: `void *(*)(void *)` — `class_getSuperclass`.
pub type ClassGetSuperclassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

/// The host-runtime symbols this slice calls: a `None` field is a null
/// C `p_*_fn` global (libobjc never opened, or the symbol absent — note
/// readiness in slice 91 does not require most of these).
#[derive(Clone, Copy, Debug, Default)]
pub struct ObjcRtSubset {
    /// C `p_sel_registerName_fn` — `sel_registerName`.
    pub sel_register_name: Option<SelRegisterNameFn>,
    /// C `p_object_getClass_fn` — `object_getClass`.
    pub object_get_class: Option<ObjectGetClassFn>,
    /// C `p_sel_getName_fn` — `sel_getName`.
    pub sel_get_name: Option<SelGetNameFn>,
    /// C `p_objc_getClass_fn` — `objc_getClass`.
    pub objc_get_class: Option<ObjectGetClassFn>,
    /// C `p_object_getIvar_fn` — `object_getIvar`.
    pub object_get_ivar: Option<ObjectGetIvarFn>,
    /// C `p_objc_msgSend_fn` — `objc_msgSend` (variadic; re-cast per call).
    pub objc_msg_send: Option<ObjcMsgSendFn>,
    /// C `p_sizealign_fn` — `NSGetSizeAndAlignment`.
    pub ns_get_size_and_alignment: Option<NsGetSizeAndAlignmentFn>,
    /// C `p_class_getSuperclass_fn` — `class_getSuperclass`.
    pub class_get_superclass: Option<ClassGetSuperclassFn>,
}

impl ObjcRtSubset {
    /// `p_sel_registerName_fn(name)`. A missing registration function or
    /// an interior-NUL name yields null (see module TODO divergence);
    /// the `host_msg_*` helpers decline on a null SEL instead of
    /// messaging with it, as C effectively assumes a non-null SEL here.
    fn register_sel(&self, name: &[u8]) -> *mut c_void {
        let Some(f) = self.sel_register_name else {
            return ptr::null_mut();
        };
        match CString::new(name) {
            Ok(cs) => {
                // SAFETY: `cs` is NUL-terminated and outlives the call;
                // the table invariant is that `f` is the real
                // `sel_registerName` (slice 91).
                unsafe { f(cs.as_ptr()) }
            }
            Err(_) => ptr::null_mut(),
        }
    }
}

// The concrete signatures C re-casts `objc_msgSend` to (`:766-768` and the
// inline typedefs at `:791,827,892`).
type MsgSendIdFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
type MsgSendLongFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_long;
type MsgSendCStrFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char;
type MsgSendGetArgumentFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, c_long);
type MsgSendSetReturnValueFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void);
type MsgSendIdCStrArgFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void;

/// Re-cast the variadic `objc_msgSend` to a concrete signature, as C does
/// with a cast at every call site. Returns `None` when the slot is null.
///
/// # Safety
/// The caller must use the result only with the argument shapes its
/// concrete signature declares, for the same receiver/selector the real
/// `objc_msgSend` would accept — the table invariant (slice 91) is that
/// the slot holds the genuine `objc_msgSend`.
unsafe fn msg_send_cast<T>(rt: &ObjcRtSubset) -> Option<T> {
    rt.objc_msg_send.map(|f| unsafe { std::mem::transmute_copy::<ObjcMsgSendFn, T>(&f) })
}

/// Port of `host_msg_id` (`:766`): `((void *(*)(void*,void*))objc_msgSend)(o, sel)`.
///
/// # Safety
/// `sel` must be a valid selector (or the call declines on null); `obj`
/// may be null — messaging nil is how C handles a null signature, and the
/// real `objc_msgSend` is nil-safe.
pub unsafe fn host_msg_id(rt: &ObjcRtSubset, obj: *mut c_void, sel: *mut c_void) -> *mut c_void {
    if sel.is_null() {
        return ptr::null_mut();
    }
    match unsafe { msg_send_cast::<MsgSendIdFn>(rt) } {
        // SAFETY: per the contract above; the cast is the C cast.
        Some(f) => unsafe { f(obj, sel) },
        None => ptr::null_mut(),
    }
}

/// Port of `host_msg_long` (`:767`). See [`host_msg_id`] for the contract.
pub unsafe fn host_msg_long(rt: &ObjcRtSubset, obj: *mut c_void, sel: *mut c_void) -> c_long {
    if sel.is_null() {
        return 0;
    }
    match unsafe { msg_send_cast::<MsgSendLongFn>(rt) } {
        // SAFETY: as above.
        Some(f) => unsafe { f(obj, sel) },
        None => 0,
    }
}

/// Port of `host_msg_cstr` (`:768`). See [`host_msg_id`] for the contract.
pub unsafe fn host_msg_cstr(
    rt: &ObjcRtSubset,
    obj: *mut c_void,
    sel: *mut c_void,
) -> *const c_char {
    if sel.is_null() {
        return ptr::null();
    }
    match unsafe { msg_send_cast::<MsgSendCStrFn>(rt) } {
        // SAFETY: as above. The returned string is host-owned.
        Some(f) => unsafe { f(obj, sel) },
        None => ptr::null(),
    }
}

/// The `getArgument:atIndex:` extraction (`:827-836`):
/// `((void (*)(void*,void*,void*,long))objc_msgSend)(inv, sel, abuf, argi)`
/// — copies the `argi`-th `NSInvocation` argument into `buf`.
///
/// # Safety
/// `buf` must be writable for the full argument size (C passes a
/// 512-byte stack buffer unchecked — see the module TODO hazard);
/// `inv`/`sel` follow [`host_msg_id`]'s contract.
pub unsafe fn host_msg_get_argument(
    rt: &ObjcRtSubset,
    inv: *mut c_void,
    sel: *mut c_void,
    buf: *mut c_void,
    index: c_long,
) {
    if sel.is_null() {
        return;
    }
    if let Some(f) = unsafe { msg_send_cast::<MsgSendGetArgumentFn>(rt) } {
        // SAFETY: per the contract above.
        unsafe { f(inv, sel, buf, index) }
    }
}

/// The `setReturnValue:` placement (`:892-893`):
/// `((void (*)(void*,void*,void*))objc_msgSend)(inv, sel, rbuf)`.
///
/// # Safety
/// `buf` must point at the return-value bytes laid out per the method
/// signature (C passes its 512-byte `rbuf`); `inv`/`sel` per contract.
pub unsafe fn host_msg_set_return_value(
    rt: &ObjcRtSubset,
    inv: *mut c_void,
    sel: *mut c_void,
    buf: *const c_void,
) {
    if sel.is_null() {
        return;
    }
    if let Some(f) = unsafe { msg_send_cast::<MsgSendSetReturnValueFn>(rt) } {
        // SAFETY: per the contract above.
        unsafe { f(inv, sel, buf) }
    }
}

/// The `signatureWithObjCTypes:` call (`:791-792`):
/// `((void *(*)(void*,void*,const char*))objc_msgSend)(sigCls, sel, types)`.
///
/// # Safety
/// `arg` must be a NUL-terminated type encoding; `obj`/`sel` per contract.
pub unsafe fn host_msg_id_with_cstr_arg(
    rt: &ObjcRtSubset,
    obj: *mut c_void,
    sel: *mut c_void,
    arg: *const c_char,
) -> *mut c_void {
    if sel.is_null() {
        return ptr::null_mut();
    }
    match unsafe { msg_send_cast::<MsgSendIdCStrArgFn>(rt) } {
        // SAFETY: per the contract above.
        Some(f) => unsafe { f(obj, sel, arg) },
        None => ptr::null_mut(),
    }
}

// ---------------------------------------------------------------------------
// Guest method info and the IMP-call outcome (local copies; see TODOs)
// ---------------------------------------------------------------------------

/// Port of `GuestMethodInfo` (`:408`): a guest IMP address plus its
/// type encoding in a fixed 256-byte, NUL-padded buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct GuestMethodInfo {
    pub imp: u64,
    pub types: [u8; GUEST_TYPES_BUF_SIZE],
}

impl GuestMethodInfo {
    /// Zero-filled info with the encoding copied in, truncated to 255
    /// bytes — the `guest_read_cstr(..., 256)` shape (`:401-407`): the
    /// last byte always stays NUL.
    pub fn new(imp: u64, types: &[u8]) -> Self {
        let mut buf = [0u8; GUEST_TYPES_BUF_SIZE];
        let n = types.len().min(GUEST_TYPES_BUF_SIZE - 1);
        buf[..n].copy_from_slice(&types[..n]);
        Self { imp, types: buf }
    }

    /// The encoding bytes up to the first NUL (the whole buffer when it
    /// contains none, which `new` prevents but a hand-built value may not).
    pub fn types_bytes(&self) -> &[u8] {
        cstr_bytes(&self.types)
    }
}

impl Default for GuestMethodInfo {
    fn default() -> Self {
        Self { imp: 0, types: [0; GUEST_TYPES_BUF_SIZE] }
    }
}

/// Bytes up to the first NUL in a fixed C buffer.
fn cstr_bytes(buf: &[u8]) -> &[u8] {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    &buf[..end]
}

/// The registers that survive a `guest_call_imp_regs` call (`:490-497`):
/// after the whole-`Cpu` restore, only `x0`, `x1`, `v0` and `v1` (as
/// `u64` pairs) keep the guest's values. The injected callback returns
/// exactly those; the C function's ignored `int` result has no analogue
/// here (C ignores it at `:875` too).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestCallOutcome {
    pub x0: u64,
    pub x1: u64,
    pub v0: [u64; 2],
    pub v1: [u64; 2],
}

impl GuestCallOutcome {
    /// `cpu.v[k][0..2]` for `k < 2` (the only vectors the return
    /// placement reads); zero for any other `k`.
    pub const fn vec(&self, k: usize) -> [u64; 2] {
        match k {
            0 => self.v0,
            1 => self.v1,
            _ => [0, 0],
        }
    }
}

// ---------------------------------------------------------------------------
// ObjC type-encoding walking (local copies of `:314-349`; see TODOs)
// ---------------------------------------------------------------------------

/// Port of `ObjCType` (`:324`): the classification `objc_classify`
/// computes for one type encoding. `fp_leaves` keeps C's `int`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjCType {
    pub is_struct: bool,
    pub is_fp_hfa: bool,
    pub scalar_fp: bool,
    pub fp_leaves: i32,
    pub all_double: bool,
    pub all_float: bool,
    pub size: c_ulong,
}

impl Default for ObjCType {
    /// The `memset(ti, 0, ...)` start of `objc_classify`, with the two
    /// all-flags then set to 1 (`:326`).
    fn default() -> Self {
        Self {
            is_struct: false,
            is_fp_hfa: false,
            scalar_fp: false,
            fp_leaves: 0,
            all_double: true,
            all_float: true,
            size: 0,
        }
    }
}

/// [`ObjcRtSubset::ns_get_size_and_alignment`] wrapper: the
/// `p_sizealign_fn(p, &sz, NULL)` calls (`:328,870`), copying the type
/// bytes into a fresh `CString` (they are a mid-string slice in C).
/// A missing function or an interior NUL yields 0 (see module TODOs).
pub fn objc_size_and_alignment(rt: &ObjcRtSubset, ty: &[u8]) -> c_ulong {
    let Some(f) = rt.ns_get_size_and_alignment else {
        return 0;
    };
    let Ok(cs) = CString::new(ty) else {
        return 0;
    };
    let mut sz: c_ulong = 0;
    // SAFETY: `cs` is NUL-terminated and outlives the call; `sz` is a
    // valid out-pointer and the alignment pointer is null, as in C.
    unsafe {
        f(cs.as_ptr(), &mut sz, ptr::null_mut());
    }
    sz
}

/// Port of `objc_skip_quals` (`:314`): skip the qualifier bytes
/// `r n N o O R V`.
pub fn objc_skip_quals(p: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < p.len() && matches!(p[i], b'r' | b'n' | b'N' | b'o' | b'O' | b'R' | b'V') {
        i += 1;
    }
    &p[i..]
}

/// Port of `objc_skip_digits` (`:315`): skip frame-offset digits.
pub fn objc_skip_digits(p: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < p.len() && p[i].is_ascii_digit() {
        i += 1;
    }
    &p[i..]
}

/// Port of `objc_type_end` (`:316-323`): the remainder of `p` just past
/// the first type encoding (struct/array bodies balanced, pointers and
/// quoted class names followed). The C `int depth` may go negative on an
/// unbalanced closer; replicated with an `i32`.
pub fn objc_type_end(p: &[u8]) -> &[u8] {
    let p = objc_skip_quals(p);
    if p.is_empty() {
        return p;
    }
    match p[0] {
        b'{' | b'[' => {
            let (open, close) = (p[0], if p[0] == b'{' { b'}' } else { b']' });
            let mut depth: i32 = 0;
            let mut i = 0;
            while i < p.len() {
                if p[i] == open {
                    depth += 1;
                } else if p[i] == close {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                i += 1;
            }
            &p[i..]
        }
        b'^' => objc_type_end(&p[1..]),
        b'"' => {
            let mut i = 1;
            while i < p.len() && p[i] != b'"' {
                i += 1;
            }
            if i < p.len() {
                i += 1;
            }
            &p[i..]
        }
        _ => &p[1..],
    }
}

/// Port of `objc_classify` (`:325-349`): classify the first encoding in
/// `ty` — struct or scalar, FP-HFA or not (with leaf count and
/// all-float / all-double), and size via `NSGetSizeAndAlignment`.
pub fn objc_classify(rt: &ObjcRtSubset, ty: &[u8]) -> ObjCType {
    let mut ti = ObjCType::default();
    let p = objc_skip_quals(ty);
    ti.size = objc_size_and_alignment(rt, p);
    if p.first() != Some(&b'{') {
        ti.scalar_fp = matches!(p.first(), Some(b'f' | b'd'));
        if p.first() == Some(&b'f') {
            ti.all_double = false;
        } else if p.first() == Some(&b'd') {
            ti.all_float = false;
        }
        return ti;
    }
    ti.is_struct = true;
    ti.is_fp_hfa = true;
    let Some(eq) = p.iter().position(|&b| b == b'=') else {
        ti.is_fp_hfa = false;
        return ti;
    };
    let mut f = &p[eq + 1..];
    while !f.is_empty() && f[0] != b'}' {
        f = objc_skip_digits(objc_skip_quals(f));
        if f.first() == Some(&b'}') {
            break;
        }
        if f.first() == Some(&b'"') {
            // Skip a quoted field name (`:337`).
            let mut i = 1;
            while i < f.len() && f[i] != b'"' {
                i += 1;
            }
            if i < f.len() {
                i += 1;
            }
            f = &f[i..];
            continue;
        }
        if f.is_empty() || f[0] == b'}' {
            break;
        }
        let sub = objc_classify(rt, f);
        if sub.is_struct {
            if !sub.is_fp_hfa {
                ti.is_fp_hfa = false;
            }
            ti.fp_leaves += sub.fp_leaves;
            ti.all_double &= sub.all_double;
            ti.all_float &= sub.all_float;
        } else if sub.scalar_fp {
            ti.fp_leaves += 1;
            if f[0] == b'f' {
                ti.all_double = false;
            } else {
                ti.all_float = false;
            }
        } else {
            ti.is_fp_hfa = false;
            ti.all_double = false;
            ti.all_float = false;
        }
        f = objc_type_end(f);
    }
    if ti.fp_leaves == 0 {
        ti.is_fp_hfa = false;
    }
    ti
}

// ---------------------------------------------------------------------------
// Dependencies injected by the integrator (see module TODOs)
// ---------------------------------------------------------------------------

/// Everything the proxy IMPs need from outside this slice: the host
/// runtime table subset, the proxy `tl_guest` ivar handle (C global
/// `tl_proxy_ivar`, `:512`), and the guest-side operations that belong
/// to other slices.
pub struct ProxyDeps<'a> {
    /// Host `objc_msgSend` & friends (slice 91's table, subset here).
    pub rt: ObjcRtSubset,
    /// C `tl_proxy_ivar`: the `Ivar` handle for `tl_guest`, or null.
    pub proxy_ivar: *mut c_void,
    /// `tl_guest_klass_of_class(cls)` (`:553-556`): the guest klass a
    /// host (mirror) class stands for, or 0 when it is not a mirror.
    pub guest_klass_of_class: &'a dyn Fn(*mut c_void) -> u64,
    /// `guest_lookup_method2(start, kc_class, class_method, selname)`
    /// (`:438-458`): `(found, info, host_super)`. `selname` borrows the
    /// host selector-name string for the duration of the call only.
    /// The proxy IMPs pass `class_method = false` and discard
    /// `host_super`, exactly as C does (`hs` is assigned but unused).
    pub lookup_method2: &'a dyn Fn(u64, u64, bool, &[u8]) -> (bool, GuestMethodInfo, u64),
    /// `rd_mem(addr, size)` (`src/tl.h:54`): zero-extended guest read.
    pub rd_mem: &'a dyn Fn(u64, c_int) -> u64,
    /// `in_regions(addr, sz)` (`src/tl.h:53`).
    pub in_regions: &'a dyn Fn(u64, u64) -> bool,
    /// `guest_call_imp_regs(imp, recv, gp, fp, stackbytes, x8)`
    /// (`:465-501`, slice 77): runs the guest IMP and returns the
    /// surviving registers. `stackbytes` is the `nsb`-byte stack window
    /// prefix (C passes the 512-byte array plus its length; the callee
    /// copies at most 512 bytes either way).
    pub call_imp_regs:
        &'a dyn Fn(u64, u64, &[u64; PROXY_GP_COUNT], &[u128; PROXY_FP_COUNT], &[u8], u64) -> GuestCallOutcome,
}

// ---------------------------------------------------------------------------
// Small byte helpers (the C `memcpy` loads/stores on the 512-byte buffers)
// ---------------------------------------------------------------------------

/// `memcpy(&v, abuf + off, 8)` on the little-endian hosts this targets.
fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[off..off + 8]);
    u64::from_le_bytes(b)
}

/// `memcpy(&v, abuf + off, 16)` into an `unsigned __int128` FP slot.
fn read_u128_le(buf: &[u8], off: usize) -> u128 {
    let mut b = [0u8; 16];
    b.copy_from_slice(&buf[off..off + 16]);
    u128::from_le_bytes(b)
}

/// `memcpy(buf + off, &v, 8)`.
fn write_u64_le(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

// ---------------------------------------------------------------------------
// Guest-object resolution (`:769-779`) and the class-kind walk (`:268-276`)
// ---------------------------------------------------------------------------

/// Port of `tl_proxy_guest_obj` (`:769-772`): the guest object pointer in
/// the proxy's `tl_guest` ivar, 0 when the ivar handle or `object_getIvar`
/// is missing.
pub fn tl_proxy_guest_obj(deps: &ProxyDeps<'_>, self_: *mut c_void) -> u64 {
    if deps.proxy_ivar.is_null() {
        return 0;
    }
    let Some(f) = deps.rt.object_get_ivar else {
        return 0;
    };
    // SAFETY: `f` is `object_getIvar` per the table invariant, and
    // `deps.proxy_ivar` is its `tl_guest` handle (or an Ivar the
    // integrator supplied in its place).
    unsafe { f(self_, deps.proxy_ivar) as usize as u64 }
}

/// Port of `tl_resolve_guest_for_proxy` (`:773-779`): returns the guest
/// object and writes its guest klass to `out_klass`. A mirror instance
/// resolves to itself with the mirror's guest klass; a plain proxy
/// unwraps its `tl_guest` ivar and reads the isa word.
pub fn tl_resolve_guest_for_proxy(
    deps: &ProxyDeps<'_>,
    self_: *mut c_void,
    out_klass: &mut u64,
) -> u64 {
    let cls = match deps.rt.object_get_class {
        // SAFETY: `object_getClass` per the table invariant.
        Some(f) => unsafe { f(self_) },
        None => ptr::null_mut(),
    };
    let gk = if cls.is_null() {
        0
    } else {
        (deps.guest_klass_of_class)(cls)
    };
    if gk != 0 {
        *out_klass = gk;
        return self_ as usize as u64;
    }
    let guest = tl_proxy_guest_obj(deps, self_);
    *out_klass = if guest != 0 {
        (deps.rd_mem)(guest, 8)
    } else {
        0
    };
    guest
}

/// Port of `tl_class_is_kind` (`:268-276`): walk from `k` testing each
/// node against `want` — guest superclass links (`rd_mem(k+8,8)`) while
/// in guest regions, host `class_getSuperclass` after that — for at most
/// 256 hops. (Plan B4 replaces this walk at assembly; see TODOs.)
pub fn tl_class_is_kind(deps: &ProxyDeps<'_>, mut k: u64, want: u64) -> bool {
    for _ in 0..CLASS_IS_KIND_MAX_HOPS {
        if k == 0 {
            break;
        }
        if k == want {
            return true;
        }
        if (deps.in_regions)(k, 40) {
            k = (deps.rd_mem)(k.wrapping_add(8), 8);
        } else if let Some(f) = deps.rt.class_get_superclass {
            // SAFETY: `f` is `class_getSuperclass` per the table invariant.
            k = unsafe { f(k as *mut c_void) } as usize as u64;
        } else {
            break;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// The proxy IMPs (`:781-898`)
// ---------------------------------------------------------------------------

/// Selector name for `sel`, or null bytes when there is no selector
/// function, no selector, or the name pointer is null (`:785-786,807-808`).
/// The returned slice borrows host-owned string storage.
fn sel_name_bytes<'a>(deps: &ProxyDeps<'_>, sel: *mut c_void) -> Option<&'a [u8]> {
    let f = deps.rt.sel_get_name?;
    if sel.is_null() {
        return None;
    }
    // SAFETY: `f` is `sel_getName` per the table invariant and returns a
    // NUL-terminated host string (or null, handled here).
    let name = unsafe { f(sel) };
    if name.is_null() {
        return None;
    }
    // SAFETY: `name` is NUL-terminated per the `sel_getName` contract.
    Some(unsafe { std::ffi::CStr::from_ptr(name) }.to_bytes())
}

/// Port of `tl_proxy_methodSignature` (`:781-793`): if the guest klass
/// has an IMP for `sel`, ask `NSMethodSignature` for
/// `signatureWithObjCTypes:` with the guest type encoding; else null.
pub fn tl_proxy_method_signature(
    deps: &ProxyDeps<'_>,
    self_: *mut c_void,
    _cmd: *mut c_void,
    sel: *mut c_void,
) -> *mut c_void {
    let mut klass: u64 = 0;
    let guest = tl_resolve_guest_for_proxy(deps, self_, &mut klass);
    if guest == 0 {
        return ptr::null_mut();
    }
    let Some(selname) = sel_name_bytes(deps, sel) else {
        return ptr::null_mut();
    };
    let (found, mi, _host_super) = (deps.lookup_method2)(klass, klass, false, selname);
    if !found || mi.imp == 0 {
        return ptr::null_mut();
    }
    // `p_objc_getClass_fn("NSMethodSignature")` (`:789`); C spells the
    // argument through `tl_objclass_fn`'s `void *` parameter.
    let Some(get_class) = deps.rt.objc_get_class else {
        return ptr::null_mut();
    };
    // SAFETY: per the table invariant, `get_class` is `objc_getClass`
    // and takes the class-name C string.
    let sig_cls = unsafe { get_class(b"NSMethodSignature\0".as_ptr() as *mut c_void) };
    if sig_cls.is_null() {
        return ptr::null_mut();
    }
    let Ok(types_cs) = CString::new(mi.types_bytes()) else {
        return ptr::null_mut();
    };
    // SAFETY: `types_cs` is NUL-terminated and outlives the call;
    // `signatureWithObjCTypes:` is the C selector at `:792`.
    unsafe {
        host_msg_id_with_cstr_arg(
            &deps.rt,
            sig_cls,
            deps.rt.register_sel(b"signatureWithObjCTypes:"),
            types_cs.as_ptr(),
        )
    }
}

/// Port of `tl_proxy_conforms` (`:794`): `conformsToProtocol:` on a proxy
/// always answers yes. (No dependencies — C reads no globals here.)
pub fn tl_proxy_conforms(
    _self: *mut c_void,
    _cmd: *mut c_void,
    _proto: *mut c_void,
) -> c_long {
    1
}

/// Port of `tl_proxy_isKindOfClass` (`:795-801`): resolve the guest
/// object/klass, then `tl_class_is_kind(klass, cls)`; 0 when there is
/// no guest object.
pub fn tl_proxy_is_kind_of_class(
    deps: &ProxyDeps<'_>,
    self_: *mut c_void,
    _cmd: *mut c_void,
    cls: *mut c_void,
) -> c_long {
    let mut k: u64 = 0;
    let guest = tl_resolve_guest_for_proxy(deps, self_, &mut k);
    if guest == 0 {
        return 0;
    }
    if tl_class_is_kind(deps, k, cls as usize as u64) {
        1
    } else {
        0
    }
}

/// The `calloc(1, 512)` sret buffer of `forwardInvocation:` (`:874,895`),
/// freed on drop — the drop is placed at C's `free(sretbuf)` point.
struct SretBuf {
    ptr: *mut u8,
}

impl SretBuf {
    fn alloc() -> Self {
        // SAFETY: plain libc allocation of the C size (1, 512).
        let p = unsafe { calloc(1, PROXY_BUF_SIZE) } as *mut u8;
        Self { ptr: p }
    }

    /// The buffer address as the guest `x8` (`:874`): 0 when calloc
    /// failed, exactly the C cast of the null pointer.
    fn addr(&self) -> u64 {
        self.ptr as usize as u64
    }

    /// `memcpy(rbuf, sretbuf, min(rsz, 512))` (`:882`); a null buffer
    /// (calloc failure) leaves the destination zeroed, as in C.
    fn copy_to(&self, dst: &mut [u8], len: usize) {
        if !self.ptr.is_null() && len > 0 {
            // SAFETY: `len <= 512` by the caller's `min`, and the
            // buffer holds 512 bytes; `dst` is the 512-byte return buffer.
            unsafe {
                ptr::copy_nonoverlapping(self.ptr, dst.as_mut_ptr(), len);
            }
        }
    }
}

impl Drop for SretBuf {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `ptr` came from `calloc` above and is freed once.
            unsafe { free(self.ptr as *mut c_void) };
            self.ptr = ptr::null_mut();
        }
    }
}

/// Port of `tl_proxy_forwardInvocation` (`:802-898`): extract the
/// `NSInvocation` arguments, marshal them per the guest type encoding,
/// call the guest IMP, and place the return value with
/// `setReturnValue:`. Always returns null (the `v@:@` IMP's void),
/// including every decline path. See the module docs for the preserved
/// quirks (varargs break, HFA->16 zero return, leaked struct copies).
pub fn tl_proxy_forward_invocation(
    deps: &ProxyDeps<'_>,
    self_: *mut c_void,
    _cmd: *mut c_void,
    inv: *mut c_void,
) -> *mut c_void {
    let mut klass: u64 = 0;
    let guest = tl_resolve_guest_for_proxy(deps, self_, &mut klass);
    if guest == 0 || deps.rt.sel_get_name.is_none() {
        return ptr::null_mut();
    }
    // `[inv selector]` then its name (`:806-808`).
    // SAFETY: `inv` is the invocation the host runtime is forwarding;
    // the registered selector is canonical.
    let sel = unsafe { host_msg_id(&deps.rt, inv, deps.rt.register_sel(b"selector")) };
    let Some(selname) = sel_name_bytes(deps, sel) else {
        return ptr::null_mut();
    };
    let selname_display = String::from_utf8_lossy(selname).into_owned();
    let (found, mi, _host_super) = (deps.lookup_method2)(klass, klass, false, selname);
    if !found || mi.imp == 0 {
        if trace_dl() {
            eprint!("tl-run: proxy forward {}: no guest IMP\n", selname_display);
        }
        return ptr::null_mut();
    }

    // Parse the guest types: return, self, cmd, args... (`:814-820`).
    let types = mi.types_bytes();
    let after_quals = objc_skip_quals(types);
    let rend = objc_type_end(after_quals);
    let ret_len = after_quals.len() - rend.len();
    let mut retcopy = [0u8; GUEST_TYPES_BUF_SIZE];
    let ret_copy_len = ret_len.min(GUEST_TYPES_BUF_SIZE - 1);
    retcopy[..ret_copy_len].copy_from_slice(&after_quals[..ret_copy_len]);
    let retcopy_bytes = cstr_bytes(&retcopy);
    let mut p: &[u8] = rend;
    for _ in 0..2 {
        p = objc_skip_digits(objc_skip_quals(p));
        if p.is_empty() {
            break;
        }
        p = objc_type_end(p);
    }

    // `[inv methodSignature]` / `[sig numberOfArguments]` (`:821-822`).
    // SAFETY: messaging `inv`/`sig` (possibly null) as in C.
    let sig = unsafe { host_msg_id(&deps.rt, inv, deps.rt.register_sel(b"methodSignature")) };
    let nargs = unsafe {
        host_msg_long(&deps.rt, sig, deps.rt.register_sel(b"numberOfArguments"))
    };

    let mut gp = [0u64; PROXY_GP_COUNT];
    let mut fp = [0u128; PROXY_FP_COUNT];
    let mut stackbytes = [0u8; PROXY_BUF_SIZE];
    let mut nsb: usize = 0;
    gp[0] = guest;
    gp[1] = sel as usize as u64;
    let mut gpidx: usize = 2;
    let mut fpidx: usize = 0;

    let mut argi: c_long = 2;
    while !p.is_empty() && argi < nargs {
        p = objc_skip_digits(objc_skip_quals(p));
        if p.is_empty() || p[0] == b'.' {
            // Varargs marker: C breaks here with no tail copy (`:832`).
            break;
        }
        let ti = objc_classify(&deps.rt, p);
        let tend = objc_type_end(p);
        let mut abuf = [0u8; PROXY_BUF_SIZE];
        // `getArgument:atIndex:` (`:836`); the selector is re-registered
        // per argument, as in C.
        // SAFETY: `abuf` is the C 512-byte scratch; see the module TODO
        // on >512-byte arguments. `inv`/`sel` per `host_msg_id`.
        unsafe {
            host_msg_get_argument(
                &deps.rt,
                inv,
                deps.rt.register_sel(b"getArgument:atIndex:"),
                abuf.as_mut_ptr() as *mut c_void,
                argi,
            );
        }
        if ti.is_struct && ti.is_fp_hfa {
            // Float HFAs travel as 16-byte pieces, double HFAs as
            // 8-byte leaves (`:838`).
            let pieces: usize = if ti.all_float && !ti.all_double {
                (ti.size as usize + 15) / 16
            } else if ti.fp_leaves > 0 {
                ti.fp_leaves as usize
            } else {
                0
            };
            if fpidx + pieces <= PROXY_FP_COUNT {
                if ti.all_float && !ti.all_double {
                    for k2 in 0..pieces {
                        fp[fpidx] = read_u128_le(&abuf, k2 * 16);
                        fpidx += 1;
                    }
                } else {
                    for k2 in 0..pieces {
                        fp[fpidx] = read_u64_le(&abuf, k2 * 8) as u128;
                        fpidx += 1;
                    }
                }
            } else {
                let cp = (ti.size as usize).min(PROXY_BUF_SIZE);
                if nsb + cp <= PROXY_BUF_SIZE {
                    stackbytes[nsb..nsb + cp].copy_from_slice(&abuf[..cp]);
                    nsb += (cp + 7) & !7;
                }
            }
        } else if !ti.is_struct && ti.scalar_fp {
            let v = read_u64_le(&abuf, 0);
            if fpidx < PROXY_FP_COUNT {
                fp[fpidx] = v as u128;
                fpidx += 1;
            } else if nsb + 8 <= PROXY_BUF_SIZE {
                write_u64_le(&mut stackbytes, nsb, v);
                nsb += 8;
            }
        } else if ti.is_struct && ti.size > 16 {
            // Darwin arm64: large structs by invisible reference. The
            // copy is malloc'd and deliberately never freed (`:849-853`).
            let cp_len = (ti.size as usize).min(PROXY_BUF_SIZE);
            // SAFETY: plain libc allocation; null is handled below
            // exactly as in C (a null copy passes 0 in the GP slot).
            let cp = unsafe { malloc(cp_len) } as *mut u8;
            if !cp.is_null() {
                // SAFETY: `cp` holds `cp_len` fresh bytes; `abuf` is the
                // zeroed 512-byte argument scratch.
                unsafe {
                    ptr::copy_nonoverlapping(abuf.as_ptr(), cp, cp_len);
                }
            }
            let v = cp as usize as u64;
            if gpidx < PROXY_GP_COUNT {
                gp[gpidx] = v;
                gpidx += 1;
            } else if nsb + 8 <= PROXY_BUF_SIZE {
                write_u64_le(&mut stackbytes, nsb, v);
                nsb += 8;
            }
        } else if ti.is_struct {
            let slots = (ti.size as usize + 7) / 8;
            for s2 in 0..slots {
                let v = read_u64_le(&abuf, s2 * 8);
                if gpidx < PROXY_GP_COUNT {
                    gp[gpidx] = v;
                    gpidx += 1;
                } else if nsb + 8 <= PROXY_BUF_SIZE {
                    write_u64_le(&mut stackbytes, nsb, v);
                    nsb += 8;
                }
            }
        } else {
            let v = read_u64_le(&abuf, 0);
            if gpidx < PROXY_GP_COUNT {
                gp[gpidx] = v;
                gpidx += 1;
            } else if nsb + 8 <= PROXY_BUF_SIZE {
                write_u64_le(&mut stackbytes, nsb, v);
                nsb += 8;
            }
        }
        argi += 1;
        p = tend;
    }

    // Return classification (`:869-874`): note `rsz` re-queries
    // `NSGetSizeAndAlignment` on the (possibly truncated) copy, and the
    // sret buffer is allocated only for non-HFA structs over 16 bytes.
    let rti = objc_classify(&deps.rt, retcopy_bytes);
    let rsz = objc_size_and_alignment(&deps.rt, retcopy_bytes) as usize;
    let rc_first = objc_skip_quals(retcopy_bytes).first().copied().unwrap_or(0);
    let sret = SretBuf::alloc();
    let x8: u64 = if rti.is_struct && !rti.is_fp_hfa && rsz > 16 {
        sret.addr()
    } else {
        0
    };

    let outcome = (deps.call_imp_regs)(mi.imp, guest, &gp, &fp, &stackbytes[..nsb], x8);

    if rc_first != b'v' && !sig.is_null() {
        let mut rbuf = [0u8; PROXY_BUF_SIZE];
        if rti.is_struct && rti.is_fp_hfa && rsz <= 16 {
            if rti.all_float && !rti.all_double {
                // `memcpy(rbuf, &cpu.v[0][0], 16)` (`:879`).
                write_u64_le(&mut rbuf, 0, outcome.v0[0]);
                write_u64_le(&mut rbuf, 8, outcome.v0[1]);
            } else {
                // One 8-byte leaf per register, at most 2 (`:880`).
                let leaves = if rti.fp_leaves > 0 {
                    (rti.fp_leaves as usize).min(2)
                } else {
                    0
                };
                for k2 in 0..leaves {
                    let v = outcome.vec(k2)[0];
                    write_u64_le(&mut rbuf, k2 * 8, v);
                }
            }
        } else if rti.is_struct && rsz > 16 {
            // Any struct > 16 lands here, but `sret` was only allocated
            // for non-HFA ones — an HFA > 16 returns the zeroed buffer.
            sret.copy_to(&mut rbuf, rsz.min(PROXY_BUF_SIZE));
        } else if rti.is_struct {
            write_u64_le(&mut rbuf, 0, outcome.x0);
            if rsz > 8 {
                write_u64_le(&mut rbuf, 8, outcome.x1);
            }
        } else if !rti.is_struct && rc_first == b'f' {
            // `memcpy(rbuf, cpu.v[0], 4)` (`:886`): low 4 bytes of v0[0].
            rbuf[..4].copy_from_slice(&outcome.v0[0].to_le_bytes()[..4]);
        } else if !rti.is_struct && rc_first == b'd' {
            write_u64_le(&mut rbuf, 0, outcome.v0[0]);
        } else {
            write_u64_le(&mut rbuf, 0, outcome.x0);
        }
        // `[inv setReturnValue:]` (`:892-893`).
        // SAFETY: `rbuf` outlives the call; `inv`/`sel` per contract.
        unsafe {
            host_msg_set_return_value(
                &deps.rt,
                inv,
                deps.rt.register_sel(b"setReturnValue:"),
                rbuf.as_ptr() as *const c_void,
            );
        }
    }
    // C frees `sretbuf` here (`:895`), before the trace line.
    drop(sret);
    if trace_dl() {
        eprint!(
            "tl-run: proxy forward {} -> guest IMP {:#x} done\n",
            selname_display, mi.imp
        );
    }
    ptr::null_mut()
}
