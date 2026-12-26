//! Slice 82 — guest `alloc`/`new` plus the NSObject fallbacks in the
//! guest branch of `try_msgsend`, and the host-superclass fallthrough.
//!
//! C sources ported (`src/hostcall.c`, function `try_msgsend` at `:1123`):
//! - `:1154-1169` — guest alloc/new: `alloc` returns
//!   `guest_alloc_instance(recv)`; `new` additionally looks up `init`
//!   instance-side on `(klass, klass)` and, on a found non-zero IMP,
//!   sets `x0 = obj` and tails into `guest_call_imp(imp, obj)`.
//! - `:1175-1201` — NSObject-ish fallbacks, reached only when the
//!   preceding `guest_lookup_method2` at `:1170-1174` found nothing or
//!   an IMP of 0: `retain`/`autorelease`/`copy`/`mutableCopy`/`self`
//!   -> recv, `release` -> 0, `retainCount` -> 1, `hash` -> `recv>>4`,
//!   `isEqual` -> pointer compare with `x2`, `class` -> `klass`,
//!   `respondsToSelector` -> fresh guest lookup of the `x2` SEL name,
//!   `isKindOfClass` -> superclass-chain walk from `klass` to `x2`.
//! - `:1202-1210` — host-superclass fallthrough: on a non-zero
//!   `host_super`, try host `class_getInstanceMethod` then
//!   `class_getClassMethod`; a hit presets `guest_host_meth`
//!   (declared `:1135`) and `goto host_dispatch` (`:1241`). Modelled
//!   here as [`GuestMsgOutcome::HostDispatch`] carrying the preset.
//! - `:1211` and `:1239` — the adjacent tail needed to keep the
//!   host-superclass precedence faithful: `init` -> recv (checked
//!   *after* `host_super`, so a host `init` wins), else nil.
//!
//! Helpers ported locally because the blocks above call them:
//! - `:384-390` `guest_read_objc_str` (SEL names for
//!   `respondsToSelector`), byte-for-byte, via the hooks trait.
//! - `:268-276` `tl_class_is_kind` (the `isKindOfClass` chain walk,
//!   256 hops, guest-superclass word or host `class_getSuperclass`).
//! - `:408` `GuestMethodInfo`, and `Cpu` from `src/tl.h:61`, defined
//!   locally (merge with shared slice definitions at integration).
//!
//! Referenced as declared stubs only (assumed to exist; see TODOs):
//! - `:648-663` `guest_alloc_instance`, `:502-509` `guest_call_imp`,
//!   `:438-458` `guest_lookup_method2` — all `static` in C today.
//! - `rd_mem`/`in_regions` (`src/memory.c:153`/`:125`, `tl.h:53-54`),
//!   `strip_pac` (`tl.h:56-58` over `strip_pac_impl`, `memory.c:181`),
//!   and `g_trace_imports` (`tl.h:38`) via the extern block below.
//! - Host `class_getInstanceMethod`/`class_getClassMethod`/
//!   `class_getSuperclass` are C file-statics (`p_getinst_fn` etc.,
//!   loaded by `objc_rt_init` at `:290-310`): injected here as the
//!   [`HostObjcLookups`] function pointers, filled by that port.
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - Order is load-bearing. Alloc/new (`:1155`) pre-empts the guest
//!   lookup entirely — a guest-defined `+alloc`/`+new` is shadowed —
//!   and runs only when `recv_is_class`. It allocates with
//!   `guest_alloc_instance(recv)` but looks `init` up on
//!   `(klass, klass, instance)`; `recv` and `klass` usually coincide,
//!   but the super-adjusted `klass` from `:1148-1151` propagates to
//!   the lookup, `class`, and `isKindOfClass` exactly as in C.
//! - `new`+`init`: `x0` is set to the new object *before*
//!   `guest_call_imp`, and this branch returns without setting `pc`
//!   itself — `guest_call_imp_regs` (`:499`) sets
//!   `pc = strip_pac(saved x30)` internally. If init is missing, its
//!   IMP is 0, or allocation returned null, `new` falls through to
//!   the plain alloc return (`x0 = obj`, possibly 0). The init
//!   lookup's own `host_super` out-param is discarded.
//! - The discarded `rd_mem(recv+32, 8)` read at `:1156` (`(void)ro`)
//!   is kept: its only effect is `rd_mem`'s fault behaviour.
//! - The fallbacks are a leak model, not real NSObject semantics:
//!   `copy`/`mutableCopy` return the receiver itself (no copy),
//!   `release` frees nothing and returns 0, `retainCount` is always
//!   1, `hash` is `recv >> 4` (high bits shifted in, low nibble
//!   dropped), and `isEqual` is a raw `x2 == recv` pointer compare.
//! - `respondsToSelector` reports the lookup's return value only:
//!   a found method with IMP 0 still answers 1 (unlike the
//!   `:1170-1174` gate, which also requires `mi.imp`). The `x2` SEL
//!   is read as a direct C string first, then via one `sel_t`
//!   dereference; a null/out-of-region `x2` or an empty name answers
//!   0 without any lookup. C's unused `abuf[512]` is omitted.
//! - `isKindOfClass` compares against `x2` at every hop *before*
//!   stepping (so `klass == x2` hits immediately, hops are capped at
//!   256, and a 0 superclass ends the walk). Guest steps read the
//!   word at `k+8` only when `[k, k+40)` is in guest regions;
//!   otherwise the host `class_getSuperclass` is used if present.
//! - Every fallback return except the host fallthrough (and
//!   `new`+`init` above) is `x0 = value; pc = strip_pac(x30)`.
//! - Trace lines keep C's format quirks: the alloc trace's second
//!   `%s` is always empty and `isz` is the literal `0` (`:1159`).
//!
//! Integration TODOs:
//! - Sequence the slices as C does: `try_guest_alloc_new` first
//!   (`None` = fall through), then the method-list slice's
//!   `guest_lookup_method2(start_node, klass, recv_is_class, sel)`
//!   gate at `:1170-1174`, then `try_guest_nsobject_fallbacks` with
//!   that lookup's `host_super` out-param and the host SEL (`hsel`,
//!   registered at `:1132`, supplied by the caller). `recv`,
//!   `klass`, `start_node`, `recv_is_class` are computed upstream
//!   at `:1140-1152` (not ported here) and arrive via
//!   [`GuestReceiverCtx`].
//! - De-`static` (or otherwise export) `guest_alloc_instance`,
//!   `guest_call_imp`, and `guest_lookup_method2` so the extern
//!   block below links, and fill [`HostObjcLookups`] from the
//!   `objc_rt_init` port. A missing host lookup pointer is treated
//!   as a null method here; C would call through the null
//!   `p_getcls_fn` pointer (the one pointer `objc_rt_init` does not
//!   require), so this is a deliberate defensive deviation.
//! - Implement `host_dispatch` (`:1241-1252` and its body) in its
//!   own slice consuming [`GuestMsgOutcome::HostDispatch`]: the
//!   preset meth must be used as `meth` first (`meth =
//!   guest_host_meth`), skipping the fresh instance/class lookups.
//! - The `TL_DUMP_METHODS`-gated dump at `:1213-1238` is not ported;
//!   the nil return and both trace lines around it are.
//! - Merge the local `Cpu`, `GuestMethodInfo`, and hooks trait with
//!   the shared definitions of the other slices; drop duplicates.

use std::ffi::{c_char, c_int, c_void, CString};
use std::ptr;

// ---------------------------------------------------------------------------
// Locally defined types (tl.h:61, hostcall.c:408)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `src/tl.h:61`: `x[31]` (x30 is LR), `sp`, `pc`,
/// flags, and the SIMD file as `simd`. Only `x0`/`x2`/`x30`/`pc` are
/// touched by this slice, exactly as in the C blocks ported above.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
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

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

/// Mirrors `GuestMethodInfo` (`hostcall.c:408`): a guest IMP plus its
/// 256-byte type-encoding buffer.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GuestMethodInfo {
    pub imp: u64,
    pub types: [c_char; 256],
}

impl Default for GuestMethodInfo {
    fn default() -> Self {
        Self {
            imp: 0,
            types: [0; 256],
        }
    }
}

/// Receiver facts computed upstream in `try_msgsend` (`:1140-1152`)
/// and consumed, unchanged, by both blocks ported here: `recv` is
/// `x0` (or the dereferenced super receiver), `klass` is `recv` for
/// a class receiver else its `isa` (possibly super-adjusted),
/// `start_node` is the first lookup chain node (`isa` for a class
/// receiver, `klass` otherwise; the superclass meta/class for
/// super sends), and `recv_is_class` marks a guest class receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestReceiverCtx {
    pub recv: u64,
    pub klass: u64,
    pub start_node: u64,
    pub recv_is_class: bool,
}

/// How a ported guest-branch block finished, modelling C's
/// `return true` versus `goto host_dispatch` with `guest_host_meth`
/// preset (`:1207-1208`, consumed at `:1242`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestMsgOutcome {
    /// C `return true`: `x0` holds the result and `pc` was set from
    /// LR (except on the `new`+`init` path, where `guest_call_imp`
    /// owns the `pc` assignment).
    Handled,
    /// C `goto host_dispatch` with `guest_host_meth` preset: the
    /// caller must dispatch `preset_meth` without re-looking it up.
    HostDispatch { preset_meth: *mut c_void },
}

// ---------------------------------------------------------------------------
// Hooks: guest memory / lookup / alloc / call, plus host lookups
// ---------------------------------------------------------------------------

/// Guest-side operations the C blocks call as free functions. The
/// core below is written against this trait so it can be tested with
/// a fake; [`CexternHooks`] binds it to the extern stubs. Methods
/// take `&self` (the C functions mutate only global/interpreter
/// state, never a receiver object).
pub trait GuestDispatchHooks {
    /// `rd_mem(addr, size)` (`memory.c:153`): little-endian read of
    /// `size` (1, 2, 4, or 8) bytes; faults are `rd_mem`'s business.
    fn rd_mem(&self, addr: u64, size: c_int) -> u64;
    /// `in_regions(addr, size)` (`memory.c:125`).
    fn in_regions(&self, addr: u64, size: u64) -> bool;
    /// `strip_pac(a)` (`tl.h:58`, over `strip_pac_impl`).
    fn strip_pac(&self, a: u64) -> u64;
    /// `guest_alloc_instance(gklass)` (`hostcall.c:648`): a fresh,
    /// zeroed guest instance of the class, or 0 on failure.
    fn guest_alloc_instance(&self, gklass: u64) -> u64;
    /// `guest_call_imp(imp, recv)` (`hostcall.c:502`): run the guest
    /// IMP with the saved registers; result is `x0` on return. The
    /// C `int` result is discarded by both call sites ported here.
    fn guest_call_imp(&self, imp: u64, recv: u64) -> bool;
    /// `guest_lookup_method2(...)` (`hostcall.c:438`): walk the
    /// guest chain from `start_node`; on a hit fill `out` and return
    /// true. On a miss that ends at a non-guest node,
    /// `*host_super_out` receives that host superclass (the C code
    /// sets it only on that exit; callers preset it to 0).
    /// `selname` is the selector's C-string contents (no NUL).
    fn guest_lookup_method2(
        &self,
        start_node: u64,
        kc_class: u64,
        class_method: bool,
        selname: &[u8],
        out: &mut GuestMethodInfo,
        host_super_out: &mut u64,
    ) -> bool;
    /// `g_trace_imports` (`tl.h:38`): gates the trace `fprintf`s.
    fn trace_imports(&self) -> bool {
        false
    }
}

/// Host runtime lookups, as the `objc_rt_init`-loaded C function
/// pointers `p_getinst_fn`/`p_getcls_fn`/`p_class_getSuperclass_fn`
/// (`hostcall.c:240`, `:267`, loaded `:292-310`). `None` models a
/// pointer `objc_rt_init` never loaded; see the TODO deviation.
#[derive(Clone, Copy, Default)]
pub struct HostObjcLookups {
    /// `class_getInstanceMethod(klass, sel)` -> method or null.
    pub get_instance_method: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    /// `class_getClassMethod(klass, sel)` -> method or null.
    pub get_class_method: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    /// `class_getSuperclass(klass)` -> superclass or null.
    pub class_get_superclass: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
}

impl HostObjcLookups {
    fn instance_method(&self, klass: u64, sel: *mut c_void) -> *mut c_void {
        match self.get_instance_method {
            // SAFETY: the caller supplies a valid host class/SEL pair,
            // as `p_getinst_fn((void*)host_super, hsel)` does in C.
            Some(f) => unsafe { f(klass as *mut c_void, sel) },
            None => ptr::null_mut(),
        }
    }

    fn class_method(&self, klass: u64, sel: *mut c_void) -> *mut c_void {
        match self.get_class_method {
            // SAFETY: same contract as `instance_method`.
            Some(f) => unsafe { f(klass as *mut c_void, sel) },
            None => ptr::null_mut(),
        }
    }

    fn superclass(&self, klass: u64) -> Option<u64> {
        match self.class_get_superclass {
            // SAFETY: `klass` is a host class pointer, as C passes.
            Some(f) => Some(unsafe { f(klass as *mut c_void) } as u64),
            None => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Extern stubs (declared; provided at integration — see TODOs)
// ---------------------------------------------------------------------------

extern "C" {
    /// `memory.c:153` `rd_mem` (real symbol, `tl.h:54`).
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `memory.c:125` `in_regions` (real symbol, `tl.h:53`).
    fn in_regions(addr: u64, size: u64) -> bool;
    /// `memory.c:181` `strip_pac_impl`, behind C's inline `strip_pac`.
    fn strip_pac_impl(a: u64) -> u64;
    /// `tl.h:38` trace flag.
    static mut g_trace_imports: bool;

    /// `hostcall.c:648` — `static` in C; assumed exported (stub).
    fn guest_alloc_instance(gklass: u64) -> u64;
    /// `hostcall.c:502` — `static` in C; assumed exported (stub).
    fn guest_call_imp(imp: u64, recv: u64) -> c_int;
    /// `hostcall.c:438` — `static` in C; assumed exported (stub).
    fn guest_lookup_method2(
        start_node: u64,
        kc_class: u64,
        class_method: c_int,
        selname: *const c_char,
        out: *mut GuestMethodInfo,
        host_super_out: *mut u64,
    ) -> c_int;
}

/// [`GuestDispatchHooks`] bound to the extern stubs above. This is
/// the integration-facing implementation; the ported logic itself
/// only ever talks to the trait.
pub struct CexternHooks;

impl GuestDispatchHooks for CexternHooks {
    fn rd_mem(&self, addr: u64, size: c_int) -> u64 {
        // SAFETY: `rd_mem` is the interpreter's validated guest read;
        // it faults (exit 139) on unreadable addresses, as in C.
        unsafe { rd_mem(addr, size) }
    }

    fn in_regions(&self, addr: u64, size: u64) -> bool {
        unsafe { in_regions(addr, size) }
    }

    fn strip_pac(&self, a: u64) -> u64 {
        unsafe { strip_pac_impl(a) }
    }

    fn guest_alloc_instance(&self, gklass: u64) -> u64 {
        unsafe { guest_alloc_instance(gklass) }
    }

    fn guest_call_imp(&self, imp: u64, recv: u64) -> bool {
        unsafe { guest_call_imp(imp, recv) != 0 }
    }

    fn guest_lookup_method2(
        &self,
        start_node: u64,
        kc_class: u64,
        class_method: bool,
        selname: &[u8],
        out: &mut GuestMethodInfo,
        host_super_out: &mut u64,
    ) -> bool {
        // `selname` arrives NUL-free by construction (selectors are
        // built NUL-terminated at `:1130-1131`, and `guest_read_objc_str`
        // names contain no interior NUL); an interior NUL degrades to
        // the empty name rather than truncating silently.
        let cname = CString::new(selname).unwrap_or_default();
        // SAFETY: `out`/`host_super_out` are live references for the
        // duration of the call, matching C's `&mi`/`&host_super`.
        unsafe {
            guest_lookup_method2(
                start_node,
                kc_class,
                class_method as c_int,
                cname.as_ptr(),
                ptr::addr_of_mut!(*out),
                ptr::addr_of_mut!(*host_super_out),
            ) != 0
        }
    }

    fn trace_imports(&self) -> bool {
        unsafe { g_trace_imports }
    }
}

// ---------------------------------------------------------------------------
// Small ported helpers
// ---------------------------------------------------------------------------

/// Exact `strcmp(selbuf, lit) == 0` for NUL-free selector contents.
#[inline]
fn sel_is(sel: &[u8], lit: &[u8]) -> bool {
    sel == lit
}

/// The C-string contents of a fixed guest buffer: up to the first NUL.
fn cstr_prefix(buf: &[u8]) -> &[u8] {
    match buf.iter().position(|&b| b == 0) {
        Some(end) => &buf[..end],
        None => buf,
    }
}

/// Shared fallback epilogue from C: `cpu.x[0] = value;
/// cpu.pc = strip_pac(cpu.x[30]); return true`.
fn finish<H: GuestDispatchHooks>(cpu: &mut Cpu, hooks: &H, value: u64) -> GuestMsgOutcome {
    cpu.x[0] = value;
    cpu.pc = hooks.strip_pac(cpu.x[30]);
    GuestMsgOutcome::Handled
}

/// Port of `guest_read_objc_str` (`hostcall.c:384-390`): copy a
/// printable-ASCII guest string into `buf`, returning whether any
/// character was read (`i > 0`). C's signed-`char` test rejects
/// bytes >= 0x80 as `< 32`; the unsigned test below (`> 126`)
/// rejects them too, so the classification is identical. A
/// non-printable at `i == 0` (or a null / out-of-region pointer)
/// returns false with `buf` untouched, exactly as in C; callers
/// preset `buf[0] = 0`, so a failed read still yields an empty name.
pub fn guest_read_objc_str<H: GuestDispatchHooks>(hooks: &H, ptr: u64, buf: &mut [u8]) -> bool {
    if ptr == 0 || !hooks.in_regions(ptr, 1) {
        return false;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let c = hooks.rd_mem(ptr.wrapping_add(i as u64), 1) as u8;
        if c == 0 {
            buf[i] = 0;
            break;
        }
        if c < 32 || c > 126 {
            if i == 0 {
                return false;
            }
            buf[i] = 0;
            break;
        }
        buf[i] = c;
        i += 1;
    }
    if !buf.is_empty() {
        buf[buf.len() - 1] = 0;
    }
    i > 0
}

/// Port of `tl_class_is_kind` (`hostcall.c:268-276`): walk from
/// `k` toward the root, at most 256 hops, testing `k == want`
/// before each step. A step reads the guest superclass word at
/// `k+8` when `[k, k+40)` is in guest regions, else asks the host
/// `class_getSuperclass` if one is loaded, else stops.
pub fn tl_class_is_kind<H: GuestDispatchHooks>(
    hooks: &H,
    host: &HostObjcLookups,
    start: u64,
    want: u64,
) -> bool {
    let mut k = start;
    for _ in 0..256 {
        if k == 0 {
            break;
        }
        if k == want {
            return true;
        }
        if hooks.in_regions(k, 40) {
            k = hooks.rd_mem(k.wrapping_add(8), 8);
        } else if let Some(sup) = host.superclass(k) {
            k = sup;
        } else {
            break;
        }
    }
    false
}

/// The `respondsToSelector` answer (`:1184-1198`): read the `x2`
/// SEL name (direct string, else one `sel_t` dereference) and run a
/// fresh guest lookup from `(start_node, klass, recv_is_class)`.
/// Only the lookup's boolean is reported — the found IMP is not
/// inspected — and no lookup runs for a null/out-of-region `x2` or
/// an empty name.
fn responds_to_selector<H: GuestDispatchHooks>(
    cpu: &Cpu,
    hooks: &H,
    ctx: &GuestReceiverCtx,
) -> bool {
    let ap = cpu.x[2];
    let an = ap != 0 && hooks.in_regions(ap, 1);
    let mut found = false;
    if an {
        let mut nb = [0u8; 512];
        // Direct string first; only on failure, the `sel_t` deref.
        if !guest_read_objc_str(hooks, ap, &mut nb) && hooks.in_regions(ap, 8) {
            let _ = guest_read_objc_str(hooks, hooks.rd_mem(ap, 8), &mut nb);
        }
        if nb[0] != 0 {
            let mut tmi = GuestMethodInfo::default();
            let mut hs = 0u64;
            found = hooks.guest_lookup_method2(
                ctx.start_node,
                ctx.klass,
                ctx.recv_is_class,
                cstr_prefix(&nb),
                &mut tmi,
                &mut hs,
            );
        }
    }
    found
}

/// Host-superclass method resolution (`:1202-1205`): instance
/// method first, class method second. Null when `host_super` is 0
/// (C never calls in that case) or neither lookup hits.
fn host_superclass_preset_method(
    host: &HostObjcLookups,
    host_super: u64,
    hsel: *mut c_void,
) -> *mut c_void {
    if host_super == 0 {
        return ptr::null_mut();
    }
    let mut hmeth = host.instance_method(host_super, hsel);
    if hmeth.is_null() {
        hmeth = host.class_method(host_super, hsel);
    }
    hmeth
}

// ---------------------------------------------------------------------------
// Alloc/new (hostcall.c:1154-1169)
// ---------------------------------------------------------------------------

/// Port of the alloc/new block. Returns `None` when the block does
/// not fire (receiver is not a class, or the selector is neither
/// `alloc` nor `new`) so the caller falls through to the guest
/// lookup, exactly as C does. On a hit the result is always
/// [`GuestMsgOutcome::Handled`] (`return true`).
///
/// `sel` is the selector's C-string contents as built at
/// `:1130-1131`. For `new` with a found `init`, `x0` is set to the
/// fresh object before `guest_call_imp` and `pc` is left to that
/// call (see the module docs); every other path returns through
/// `strip_pac(x30)`.
pub fn try_guest_alloc_new<H: GuestDispatchHooks>(
    cpu: &mut Cpu,
    hooks: &H,
    ctx: &GuestReceiverCtx,
    sel: &[u8],
) -> Option<GuestMsgOutcome> {
    if !(ctx.recv_is_class && (sel_is(sel, b"alloc") || sel_is(sel, b"new"))) {
        return None;
    }
    // C reads `rd_mem(recv+32, 8)` into `ro` and discards it. Kept
    // for fault-behaviour parity; the value is unused.
    let _ro = hooks.rd_mem(ctx.recv.wrapping_add(32), 8);
    let obj = hooks.guest_alloc_instance(ctx.recv);
    if hooks.trace_imports() {
        // C: `fprintf(stderr, "tl-run: guest %s %s -> obj=%p isz=%u\n",
        // selbuf, recv_is_class ? "" : "", obj, 0)` — the second %s is
        // always empty here and isz is the literal 0.
        eprintln!(
            "tl-run: guest {} {} -> obj={:p} isz={}",
            String::from_utf8_lossy(sel),
            "",
            obj as *const c_void,
            0
        );
    }
    if obj != 0 && sel_is(sel, b"new") {
        let mut mi = GuestMethodInfo::default();
        let mut hsup = 0u64;
        if hooks.guest_lookup_method2(ctx.klass, ctx.klass, false, b"init", &mut mi, &mut hsup)
            && mi.imp != 0
        {
            cpu.x[0] = obj;
            // C discards the int result; `guest_call_imp_regs` sets
            // `pc = strip_pac(saved x30)` before returning, so this
            // path deliberately does not touch `pc` itself.
            let _ = hooks.guest_call_imp(mi.imp, obj);
            return Some(GuestMsgOutcome::Handled);
        }
    }
    cpu.x[0] = obj;
    cpu.pc = hooks.strip_pac(cpu.x[30]);
    Some(GuestMsgOutcome::Handled)
}

// ---------------------------------------------------------------------------
// NSObject fallbacks + host-superclass fallthrough (hostcall.c:1175-1239)
// ---------------------------------------------------------------------------

/// Port of the NSObject fallbacks, the host-superclass
/// fallthrough, and the `init`/nil tail. Precondition, as in C:
/// the guest lookup at `:1170-1174` has already run and failed (or
/// returned IMP 0), and `host_super` is its out-param (0 when the
/// walk ended inside the guest chain). `hsel` is the host SEL
/// registered from the selector name at `:1132`.
///
/// Selector order is C's exactly: identity group, `release`,
/// `retainCount`, `hash`, `isEqual`, `class`, `respondsToSelector`,
/// `isKindOfClass`, host-superclass preset, `init`, nil. The
/// `TL_DUMP_METHODS` block between the nil trace and the nil return
/// is not ported (see TODOs).
pub fn try_guest_nsobject_fallbacks<H: GuestDispatchHooks>(
    cpu: &mut Cpu,
    hooks: &H,
    host: &HostObjcLookups,
    ctx: &GuestReceiverCtx,
    sel: &[u8],
    hsel: *mut c_void,
    host_super: u64,
) -> GuestMsgOutcome {
    let recv = ctx.recv;
    let klass = ctx.klass;

    if sel_is(sel, b"retain")
        || sel_is(sel, b"autorelease")
        || sel_is(sel, b"copy")
        || sel_is(sel, b"mutableCopy")
        || sel_is(sel, b"self")
    {
        return finish(cpu, hooks, recv);
    }
    if sel_is(sel, b"release") {
        return finish(cpu, hooks, 0);
    }
    if sel_is(sel, b"retainCount") {
        return finish(cpu, hooks, 1);
    }
    if sel_is(sel, b"hash") {
        return finish(cpu, hooks, recv >> 4);
    }
    if sel_is(sel, b"isEqual") {
        return finish(cpu, hooks, if cpu.x[2] == recv { 1 } else { 0 });
    }
    if sel_is(sel, b"class") {
        return finish(cpu, hooks, klass);
    }
    if sel_is(sel, b"respondsToSelector") {
        let found = responds_to_selector(cpu, hooks, ctx);
        return finish(cpu, hooks, if found { 1 } else { 0 });
    }
    if sel_is(sel, b"isKindOfClass") {
        let is_kind = tl_class_is_kind(hooks, host, klass, cpu.x[2]);
        return finish(cpu, hooks, if is_kind { 1 } else { 0 });
    }
    if host_super != 0 {
        let hmeth = host_superclass_preset_method(host, host_super, hsel);
        if !hmeth.is_null() {
            if hooks.trace_imports() {
                eprintln!(
                    "tl-run: guest msgSend sel={} -> host superclass IMP {:p} (recv guest obj)",
                    String::from_utf8_lossy(sel),
                    hmeth
                );
            }
            // C: `guest_host_meth = hmeth; goto host_dispatch;`
            return GuestMsgOutcome::HostDispatch { preset_meth: hmeth };
        }
    }
    if sel_is(sel, b"init") {
        return finish(cpu, hooks, recv);
    }
    if hooks.trace_imports() {
        eprintln!(
            "tl-run: guest msgSend sel={} no guest IMP (host_super={:#x}) -> nil",
            String::from_utf8_lossy(sel),
            host_super
        );
    }
    finish(cpu, hooks, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::ptr;

    const LR_RAW: u64 = 0xABCD_0000_0001_2340;
    const PC_STRIPPED: u64 = 0x0000_0001_2340;
    const PC_SENTINEL: u64 = 0xDEAD_0000_0000_0001;

    fn cpu_with(x2: u64) -> Cpu {
        let mut cpu = Cpu::new();
        cpu.x[2] = x2;
        cpu.x[30] = LR_RAW;
        cpu.pc = PC_SENTINEL;
        cpu
    }

    fn ctx(recv: u64, klass: u64, start_node: u64, recv_is_class: bool) -> GuestReceiverCtx {
        GuestReceiverCtx {
            recv,
            klass,
            start_node,
            recv_is_class,
        }
    }

    /// Fake hooks: byte-addressable guest memory over named regions,
    /// a scripted lookup table, and recorded alloc/IMP calls.
    struct FakeHooks {
        regions: Vec<(u64, u64)>,
        mem: RefCell<HashMap<u64, u8>>,
        alloc_result: Cell<u64>,
        alloc_calls: RefCell<Vec<u64>>,
        imp_calls: RefCell<Vec<(u64, u64)>>,
        /// (selector contents, IMP) pairs the lookup "finds".
        found: Vec<(Vec<u8>, u64)>,
        lookup_calls: RefCell<Vec<(u64, u64, bool, Vec<u8>)>>,
        host_super_on_miss: Cell<u64>,
    }

    impl FakeHooks {
        fn new(regions: &[(u64, u64)], alloc_result: u64) -> Self {
            Self {
                regions: regions.to_vec(),
                mem: RefCell::new(HashMap::new()),
                alloc_result: Cell::new(alloc_result),
                alloc_calls: RefCell::new(Vec::new()),
                imp_calls: RefCell::new(Vec::new()),
                found: Vec::new(),
                lookup_calls: RefCell::new(Vec::new()),
                host_super_on_miss: Cell::new(0),
            }
        }

        fn with_found(regions: &[(u64, u64)], alloc_result: u64, found: &[(&[u8], u64)]) -> Self {
            let mut h = Self::new(regions, alloc_result);
            h.found = found.iter().map(|(s, imp)| (s.to_vec(), *imp)).collect();
            h
        }

        fn put_bytes(&self, addr: u64, bytes: &[u8]) {
            let mut mem = self.mem.borrow_mut();
            for (i, b) in bytes.iter().enumerate() {
                mem.insert(addr + i as u64, *b);
            }
        }

        fn put_u64(&self, addr: u64, v: u64) {
            self.put_bytes(addr, &v.to_le_bytes());
        }

        fn put_cstr(&self, addr: u64, s: &[u8]) {
            self.put_bytes(addr, s);
            self.mem.borrow_mut().insert(addr + s.len() as u64, 0);
        }
    }

    impl GuestDispatchHooks for FakeHooks {
        fn rd_mem(&self, addr: u64, size: c_int) -> u64 {
            let mem = self.mem.borrow();
            let mut v = 0u64;
            for i in 0..size as u64 {
                let b = mem.get(&addr.wrapping_add(i)).copied().unwrap_or(0);
                v |= (b as u64) << (8 * i);
            }
            v
        }

        fn in_regions(&self, addr: u64, size: u64) -> bool {
            let end = addr.wrapping_add(size);
            end >= addr && self.regions.iter().any(|&(lo, hi)| lo <= addr && end <= hi)
        }

        fn strip_pac(&self, a: u64) -> u64 {
            a & 0x0000_FFFF_FFFF_FFFF
        }

        fn guest_alloc_instance(&self, gklass: u64) -> u64 {
            self.alloc_calls.borrow_mut().push(gklass);
            self.alloc_result.get()
        }

        fn guest_call_imp(&self, imp: u64, recv: u64) -> bool {
            self.imp_calls.borrow_mut().push((imp, recv));
            true
        }

        fn guest_lookup_method2(
            &self,
            start_node: u64,
            kc_class: u64,
            class_method: bool,
            selname: &[u8],
            out: &mut GuestMethodInfo,
            host_super_out: &mut u64,
        ) -> bool {
            self.lookup_calls.borrow_mut().push((
                start_node,
                kc_class,
                class_method,
                selname.to_vec(),
            ));
            match self.found.iter().find(|(s, _)| s.as_slice() == selname) {
                Some((_, imp)) => {
                    out.imp = *imp;
                    true
                }
                None => {
                    *host_super_out = self.host_super_on_miss.get();
                    false
                }
            }
        }
    }

    // -- alloc / new ---------------------------------------------------------

    #[test]
    fn alloc_on_class_allocates_recv_and_returns_through_lr() {
        // Even with an init IMP available, `alloc` must not call it.
        let hooks = FakeHooks::with_found(&[], 0xA110C, &[(b"init", 0x1000)]);
        let c = ctx(0xC1A55, 0xC1A55, 0x5A17, true);
        let mut cpu = cpu_with(0);
        let out = try_guest_alloc_new(&mut cpu, &hooks, &c, b"alloc");
        assert_eq!(out, Some(GuestMsgOutcome::Handled));
        assert_eq!(*hooks.alloc_calls.borrow(), vec![0xC1A55]);
        assert_eq!(cpu.x[0], 0xA110C);
        assert_eq!(cpu.pc, PC_STRIPPED);
        assert!(hooks.lookup_calls.borrow().is_empty());
        assert!(hooks.imp_calls.borrow().is_empty());
    }

    #[test]
    fn alloc_new_only_fire_for_class_receivers() {
        let hooks = FakeHooks::new(&[], 0xA110C);
        let inst = ctx(0x1000, 0x2000, 0x2000, false);
        let mut cpu = cpu_with(0);
        assert_eq!(try_guest_alloc_new(&mut cpu, &hooks, &inst, b"alloc"), None);
        assert_eq!(try_guest_alloc_new(&mut cpu, &hooks, &inst, b"new"), None);
        // Neither selector on a class receiver.
        let class = ctx(0x3000, 0x3000, 0x4000, true);
        assert_eq!(
            try_guest_alloc_new(&mut cpu, &hooks, &class, b"description"),
            None
        );
        assert!(hooks.alloc_calls.borrow().is_empty());
        assert_eq!(cpu.pc, PC_SENTINEL);
    }

    #[test]
    fn new_with_init_sets_x0_then_calls_imp_without_touching_pc() {
        const IMP: u64 = 0x1A17;
        let hooks = FakeHooks::with_found(&[], 0x0B1E, &[(b"init", IMP)]);
        // recv and klass differ (super-adjusted klass): alloc uses
        // recv, the init lookup uses (klass, klass, instance).
        let c = ctx(0x10000, 0x20000, 0x30000, true);
        let mut cpu = cpu_with(0);
        let out = try_guest_alloc_new(&mut cpu, &hooks, &c, b"new");
        assert_eq!(out, Some(GuestMsgOutcome::Handled));
        assert_eq!(*hooks.alloc_calls.borrow(), vec![0x10000]);
        assert_eq!(cpu.x[0], 0x0B1E);
        assert_eq!(*hooks.imp_calls.borrow(), vec![(IMP, 0x0B1E)]);
        // pc belongs to guest_call_imp_regs in C; the core leaves it.
        assert_eq!(cpu.pc, PC_SENTINEL);
        let calls = hooks.lookup_calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, 0x20000); // start_node = klass
        assert_eq!(calls[0].1, 0x20000); // kc_class = klass
        assert!(!calls[0].2); // instance side
        assert!(sel_is(&calls[0].3, b"init"));
    }

    #[test]
    fn new_without_usable_init_falls_back_to_plain_alloc_return() {
        // init not found at all.
        let hooks = FakeHooks::new(&[], 0x0B1E);
        let c = ctx(0x10000, 0x10000, 0x20000, true);
        let mut cpu = cpu_with(0);
        assert_eq!(
            try_guest_alloc_new(&mut cpu, &hooks, &c, b"new"),
            Some(GuestMsgOutcome::Handled)
        );
        assert_eq!(cpu.x[0], 0x0B1E);
        assert_eq!(cpu.pc, PC_STRIPPED);
        assert!(hooks.imp_calls.borrow().is_empty());

        // init found but IMP == 0: same fallthrough.
        let hooks = FakeHooks::with_found(&[], 0x0B1E, &[(b"init", 0)]);
        let mut cpu = cpu_with(0);
        assert_eq!(
            try_guest_alloc_new(&mut cpu, &hooks, &c, b"new"),
            Some(GuestMsgOutcome::Handled)
        );
        assert_eq!(cpu.x[0], 0x0B1E);
        assert_eq!(cpu.pc, PC_STRIPPED);
        assert!(hooks.imp_calls.borrow().is_empty());
    }

    #[test]
    fn new_with_null_allocation_never_looks_up_init() {
        let hooks = FakeHooks::with_found(&[], 0, &[(b"init", 0x1A17)]);
        let c = ctx(0x10000, 0x10000, 0x20000, true);
        let mut cpu = cpu_with(0);
        assert_eq!(
            try_guest_alloc_new(&mut cpu, &hooks, &c, b"new"),
            Some(GuestMsgOutcome::Handled)
        );
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, PC_STRIPPED);
        assert!(hooks.lookup_calls.borrow().is_empty());
        assert!(hooks.imp_calls.borrow().is_empty());
    }

    // -- plain NSObject fallbacks -------------------------------------------

    #[test]
    fn identity_group_returns_recv_for_all_five_selectors() {
        let hooks = FakeHooks::new(&[], 0);
        let host = HostObjcLookups::default();
        let c = ctx(0x5E17, 0xC1A55, 0xC1A55, false);
        let sels: [&[u8]; 5] = [b"retain", b"autorelease", b"copy", b"mutableCopy", b"self"];
        for sel in sels {
            let mut cpu = cpu_with(0);
            let out =
                try_guest_nsobject_fallbacks(&mut cpu, &hooks, &host, &c, sel, ptr::null_mut(), 0);
            assert_eq!(out, GuestMsgOutcome::Handled, "sel={sel:?}");
            assert_eq!(cpu.x[0], 0x5E17, "sel={sel:?}");
            assert_eq!(cpu.pc, PC_STRIPPED, "sel={sel:?}");
        }
    }

    #[test]
    fn release_retaincount_hash_is_equal_class_values() {
        let hooks = FakeHooks::new(&[], 0);
        let host = HostObjcLookups::default();
        let c = ctx(0xABCDE0, 0xC1A55, 0xC1A55, false);

        let mut cpu = cpu_with(0);
        try_guest_nsobject_fallbacks(&mut cpu, &hooks, &host, &c, b"release", ptr::null_mut(), 0);
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, PC_STRIPPED);

        let mut cpu = cpu_with(0);
        try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"retainCount",
            ptr::null_mut(),
            0,
        );
        assert_eq!(cpu.x[0], 1);

        let mut cpu = cpu_with(0);
        try_guest_nsobject_fallbacks(&mut cpu, &hooks, &host, &c, b"hash", ptr::null_mut(), 0);
        assert_eq!(cpu.x[0], 0xABCDE0 >> 4);
        assert_eq!(cpu.x[0], 0xABCDE);

        // isEqual: raw pointer compare of x2 against recv.
        let mut cpu = cpu_with(0xABCDE0);
        try_guest_nsobject_fallbacks(&mut cpu, &hooks, &host, &c, b"isEqual", ptr::null_mut(), 0);
        assert_eq!(cpu.x[0], 1);
        let mut cpu = cpu_with(0xABCDE4);
        try_guest_nsobject_fallbacks(&mut cpu, &hooks, &host, &c, b"isEqual", ptr::null_mut(), 0);
        assert_eq!(cpu.x[0], 0);

        // class: the computed klass, not recv and not isa-as-stored.
        let mut cpu = cpu_with(0);
        try_guest_nsobject_fallbacks(&mut cpu, &hooks, &host, &c, b"class", ptr::null_mut(), 0);
        assert_eq!(cpu.x[0], 0xC1A55);
        assert_eq!(cpu.pc, PC_STRIPPED);
    }

    #[test]
    fn fallbacks_preempt_the_host_superclass_fallthrough() {
        // retain is answered as recv even when host_super has a method.
        unsafe extern "C" fn any_method(_k: *mut c_void, _s: *mut c_void) -> *mut c_void {
            0x9E7 as *mut c_void
        }
        let hooks = FakeHooks::new(&[], 0);
        let host = HostObjcLookups {
            get_instance_method: Some(any_method),
            get_class_method: None,
            class_get_superclass: None,
        };
        let c = ctx(0x5E17, 0xC1A55, 0xC1A55, false);
        let mut cpu = cpu_with(0);
        let out = try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"retain",
            ptr::null_mut(),
            0x4057,
        );
        assert_eq!(out, GuestMsgOutcome::Handled);
        assert_eq!(cpu.x[0], 0x5E17);
    }

    // -- respondsToSelector ---------------------------------------------------

    #[test]
    fn responds_to_selector_direct_string_found_and_missed() {
        let regions = [(0x8000u64, 0x9000u64)];
        let hooks = FakeHooks::with_found(&regions, 0, &[(b"doThing", 0xD01)]);
        hooks.put_cstr(0x8100, b"doThing");
        let c = ctx(0x1000, 0x2000, 0x3000, true);
        let host = HostObjcLookups::default();

        let mut cpu = cpu_with(0x8100);
        try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"respondsToSelector",
            ptr::null_mut(),
            0,
        );
        assert_eq!(cpu.x[0], 1);
        assert_eq!(cpu.pc, PC_STRIPPED);
        let calls = hooks.lookup_calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].0, calls[0].1, calls[0].2), (0x3000, 0x2000, true));
        assert!(sel_is(&calls[0].3, b"doThing"));
        drop(calls);

        // Same name, not in the table: lookup runs, answer is 0.
        hooks.put_cstr(0x8200, b"noSuchSel");
        let mut cpu = cpu_with(0x8200);
        try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"respondsToSelector",
            ptr::null_mut(),
            0,
        );
        assert_eq!(cpu.x[0], 0);
    }

    #[test]
    fn responds_to_selector_found_with_zero_imp_still_answers_one() {
        // C reports the lookup boolean only; IMP 0 is not checked here.
        let regions = [(0x8000u64, 0x9000u64)];
        let hooks = FakeHooks::with_found(&regions, 0, &[(b"zeroImp", 0)]);
        hooks.put_cstr(0x8100, b"zeroImp");
        let c = ctx(0x1000, 0x2000, 0x2000, false);
        let host = HostObjcLookups::default();
        let mut cpu = cpu_with(0x8100);
        try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"respondsToSelector",
            ptr::null_mut(),
            0,
        );
        assert_eq!(cpu.x[0], 1);
    }

    #[test]
    fn responds_to_selector_via_sel_t_deref() {
        let regions = [(0x8000u64, 0x9000u64)];
        let hooks = FakeHooks::with_found(&regions, 0, &[(b"viaDeref", 0xD02)]);
        // Slot at 0x8300 holds a pointer to the name at 0x8400. The
        // pointer's low byte is 0x00, so the direct read sees "" and
        // fails, then the sel_t dereference reads the name.
        hooks.put_u64(0x8300, 0x8400);
        hooks.put_cstr(0x8400, b"viaDeref");
        let c = ctx(0x1000, 0x2000, 0x2000, false);
        let host = HostObjcLookups::default();
        let mut cpu = cpu_with(0x8300);
        try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"respondsToSelector",
            ptr::null_mut(),
            0,
        );
        assert_eq!(cpu.x[0], 1);
        let calls = hooks.lookup_calls.borrow();
        assert_eq!(calls.len(), 1);
        assert!(sel_is(&calls[0].3, b"viaDeref"));
    }

    #[test]
    fn responds_to_selector_null_or_out_of_region_arg_never_looks_up() {
        let regions = [(0x8000u64, 0x9000u64)];
        let hooks = FakeHooks::new(&regions, 0);
        let c = ctx(0x1000, 0x2000, 0x2000, false);
        let host = HostObjcLookups::default();
        for ap in [0u64, 0x7777_0000] {
            let mut cpu = cpu_with(ap);
            try_guest_nsobject_fallbacks(
                &mut cpu,
                &hooks,
                &host,
                &c,
                b"respondsToSelector",
                ptr::null_mut(),
                0,
            );
            assert_eq!(cpu.x[0], 0, "ap={ap:#x}");
            assert_eq!(cpu.pc, PC_STRIPPED);
        }
        assert!(hooks.lookup_calls.borrow().is_empty());
    }

    // -- isKindOfClass ---------------------------------------------------------

    unsafe extern "C" fn fake_host_super(p: *mut c_void) -> *mut c_void {
        match p as u64 {
            0xA000 => 0xB000 as *mut c_void,
            0xB000 => 0xC000 as *mut c_void,
            _ => ptr::null_mut(),
        }
    }

    #[test]
    fn is_kind_of_class_walks_guest_chain() {
        // K1 (0x1000) -> K2 (0x1100) -> K3 (0x1200) -> 0, via k+8 words.
        let regions = [(0x1000u64, 0x1300u64)];
        let hooks = FakeHooks::new(&regions, 0);
        hooks.put_u64(0x1000 + 8, 0x1100);
        hooks.put_u64(0x1100 + 8, 0x1200);
        hooks.put_u64(0x1200 + 8, 0);
        let c = ctx(0x9000, 0x1000, 0x1000, false);
        let host = HostObjcLookups::default();

        for (want, expect) in [(0x1000u64, 1u64), (0x1100, 1), (0x1200, 1), (0x9999, 0)] {
            let mut cpu = cpu_with(want);
            try_guest_nsobject_fallbacks(
                &mut cpu,
                &hooks,
                &host,
                &c,
                b"isKindOfClass",
                ptr::null_mut(),
                0,
            );
            assert_eq!(cpu.x[0], expect, "want={want:#x}");
            assert_eq!(cpu.pc, PC_STRIPPED);
        }
    }

    #[test]
    fn is_kind_of_class_steps_to_host_superclass_off_guest_regions() {
        let hooks = FakeHooks::new(&[], 0);
        let host = HostObjcLookups {
            get_instance_method: None,
            get_class_method: None,
            class_get_superclass: Some(fake_host_super),
        };
        // klass is a host class (not in guest regions): the walk
        // continues through class_getSuperclass.
        let c = ctx(0x9000, 0xA000, 0xA000, false);
        let mut cpu = cpu_with(0xC000);
        try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"isKindOfClass",
            ptr::null_mut(),
            0,
        );
        assert_eq!(cpu.x[0], 1);

        let mut cpu = cpu_with(0xD000);
        try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"isKindOfClass",
            ptr::null_mut(),
            0,
        );
        assert_eq!(cpu.x[0], 0);
    }

    #[test]
    fn is_kind_of_class_cycle_terminates_at_256_hops() {
        let regions = [(0x1000u64, 0x1100u64)];
        let hooks = FakeHooks::new(&regions, 0);
        hooks.put_u64(0x1000 + 8, 0x1000); // self-superclass cycle
        let c = ctx(0x9000, 0x1000, 0x1000, false);
        let host = HostObjcLookups::default();
        let mut cpu = cpu_with(0x9999);
        try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"isKindOfClass",
            ptr::null_mut(),
            0,
        );
        assert_eq!(cpu.x[0], 0);
    }

    // -- host-superclass fallthrough, init, nil -------------------------------

    unsafe extern "C" fn inst_method(_k: *mut c_void, _s: *mut c_void) -> *mut c_void {
        0x1111 as *mut c_void
    }

    unsafe extern "C" fn cls_method(_k: *mut c_void, _s: *mut c_void) -> *mut c_void {
        0x2222 as *mut c_void
    }

    unsafe extern "C" fn null_method(_k: *mut c_void, _s: *mut c_void) -> *mut c_void {
        ptr::null_mut()
    }

    #[test]
    fn host_superclass_preset_prefers_instance_then_class_method() {
        let hooks = FakeHooks::new(&[], 0);
        let c = ctx(0x5E17, 0xC1A55, 0xC1A55, false);

        // Instance method wins over class method; cpu untouched.
        let host = HostObjcLookups {
            get_instance_method: Some(inst_method),
            get_class_method: Some(cls_method),
            class_get_superclass: None,
        };
        let mut cpu = cpu_with(0);
        let out = try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"hostThing",
            ptr::null_mut(),
            0x4057,
        );
        assert_eq!(
            out,
            GuestMsgOutcome::HostDispatch {
                preset_meth: 0x1111 as *mut c_void
            }
        );
        assert_eq!(cpu.pc, PC_SENTINEL);

        // Null instance method falls back to the class method.
        let host = HostObjcLookups {
            get_instance_method: Some(null_method),
            get_class_method: Some(cls_method),
            class_get_superclass: None,
        };
        let mut cpu = cpu_with(0);
        let out = try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"hostThing",
            ptr::null_mut(),
            0x4057,
        );
        assert_eq!(
            out,
            GuestMsgOutcome::HostDispatch {
                preset_meth: 0x2222 as *mut c_void
            }
        );
    }

    #[test]
    fn host_superclass_miss_falls_to_init_then_nil() {
        let hooks = FakeHooks::new(&[], 0);
        let host = HostObjcLookups {
            get_instance_method: Some(null_method),
            get_class_method: Some(null_method),
            class_get_superclass: None,
        };
        let c = ctx(0x5E17, 0xC1A55, 0xC1A55, false);

        // init after a host-superclass miss still answers recv:
        // the host check precedes init in C, and a miss falls through.
        let mut cpu = cpu_with(0);
        let out = try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"init",
            ptr::null_mut(),
            0x4057,
        );
        assert_eq!(out, GuestMsgOutcome::Handled);
        assert_eq!(cpu.x[0], 0x5E17);
        assert_eq!(cpu.pc, PC_STRIPPED);

        // Unknown selector with a host superclass that has no method: nil.
        let mut cpu = cpu_with(0);
        let out = try_guest_nsobject_fallbacks(
            &mut cpu,
            &hooks,
            &host,
            &c,
            b"bogusSel",
            ptr::null_mut(),
            0x4057,
        );
        assert_eq!(out, GuestMsgOutcome::Handled);
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, PC_STRIPPED);
    }

    #[test]
    fn init_and_nil_without_any_host_superclass() {
        let hooks = FakeHooks::new(&[], 0);
        let host = HostObjcLookups::default();
        let c = ctx(0x5E17, 0xC1A55, 0xC1A55, false);

        let mut cpu = cpu_with(0);
        try_guest_nsobject_fallbacks(&mut cpu, &hooks, &host, &c, b"init", ptr::null_mut(), 0);
        assert_eq!(cpu.x[0], 0x5E17);
        assert_eq!(cpu.pc, PC_STRIPPED);

        let mut cpu = cpu_with(0);
        try_guest_nsobject_fallbacks(&mut cpu, &hooks, &host, &c, b"bogusSel", ptr::null_mut(), 0);
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, PC_STRIPPED);
    }

    // -- guest_read_objc_str ----------------------------------------------------

    #[test]
    fn guest_read_objc_str_classification_and_truncation() {
        let regions = [(0x8000u64, 0x9000u64)];
        let hooks = FakeHooks::new(&regions, 0);
        hooks.put_cstr(0x8100, b"hi there");
        let mut buf = [0u8; 512];
        assert!(guest_read_objc_str(&hooks, 0x8100, &mut buf));
        assert_eq!(cstr_prefix(&buf), &b"hi there"[..]);

        // Empty string: false, buf[0] = 0.
        hooks.put_bytes(0x8200, &[0]);
        let mut buf = [0xFFu8; 512];
        assert!(!guest_read_objc_str(&hooks, 0x8200, &mut buf));
        assert_eq!(buf[0], 0);

        // Non-printable first byte (also covers >= 0x80): false, buf
        // untouched beyond the caller's preset.
        hooks.put_bytes(0x8300, &[0x80, b'a', 0]);
        let mut buf = [0u8; 512];
        assert!(!guest_read_objc_str(&hooks, 0x8300, &mut buf));
        assert_eq!(buf[0], 0);

        // Non-printable later: truncated string, still true.
        hooks.put_bytes(0x8400, b"ab\x01");
        hooks.mem.borrow_mut().insert(0x8403, 0);
        let mut buf = [0u8; 512];
        assert!(guest_read_objc_str(&hooks, 0x8400, &mut buf));
        assert_eq!(cstr_prefix(&buf), &b"ab"[..]);

        // Null pointer / out of region: false.
        let mut buf = [0u8; 512];
        assert!(!guest_read_objc_str(&hooks, 0, &mut buf));
        assert!(!guest_read_objc_str(&hooks, 0x7777_0000, &mut buf));

        // bufsz truncation: C loop stops at bufsz-1 and NULs the last
        // byte, so a 4-byte buffer holds 3 characters.
        hooks.put_cstr(0x8500, b"abcdef");
        let mut buf = [0u8; 4];
        assert!(guest_read_objc_str(&hooks, 0x8500, &mut buf));
        assert_eq!(cstr_prefix(&buf), &b"abc"[..]);
    }
}
