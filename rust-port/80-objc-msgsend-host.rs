//! Slice 80 — `objc_msgSend` host path (`try_msgsend`): signature-driven
//! marshaling from guest arm64 registers to a SysV host call.
//!
//! C sources ported:
//! - `src/hostcall.c:314-323` — `objc_skip_quals` (qualifier set
//!   `"rnNoORV"`), `objc_skip_digits`, `objc_type_end` (brace/bracket
//!   depth scan, `^` recursion, quoted-name skip).
//! - `src/hostcall.c:324-349` — `ObjCType` and `objc_classify`: size via
//!   `NSGetSizeAndAlignment` (`hostcall.c:328`, third arg NULL), HFA
//!   detection over struct fields, `all_float`/`all_double` leaf tracking.
//! - `src/hostcall.c:233-267` (subset) and `:286-313` — the objc-runtime
//!   function-pointer typedefs and the lazy `objc_rt_init` that `dlopen`s
//!   libobjc plus CoreFoundation's `NSGetSizeAndAlignment` and only marks
//!   ready when sel_registerName/object_getClass/class_getInstanceMethod/
//!   method_getTypeEncoding/NSGetSizeAndAlignment all resolved.
//! - `src/hostcall.c:281-285` — `tl_recv_is_class` (metaclass probe used by
//!   the host-superclass / class-method fallbacks).
//! - `src/hostcall.c:1123-1134` — `try_msgsend` preliminaries that belong
//!   to the host path: `_stret`/`Super` name tests, `objc_rt_init` gate,
//!   super-receiver deref `rd_mem(cpu.x[0],8)`, selector read (≤500 bytes
//!   via `rd_mem(...,1)`), `sel_registerName`, nil-receiver early return.
//! - `src/hostcall.c:1241-1389` — `host_dispatch:` onward in
//!   `try_msgsend`: method lookup (instance/class/super/metaclass), the
//!   no-method `tl_host_call` fallback passing 8 guest stack words, type
//!   -encoding parse (ret copy capped at 255 bytes), SysV `use_sret`
//!   classification, GP/FP/struct argument placement, varargs tail,
//!   guest-object proxy substitution hooks, `tl_host_call_fp` through
//!   `objc_msgSend_stret` when `use_sret`, and return distribution.
//! - `src/tl.h:28-32` — `tl_host_call` / `tl_host_call_fp` declarations;
//!   `src/tl.h:53-58` — `rd_mem` / `in_regions` / `strip_pac`;
//!   `src/tl.h:61` — `Cpu` layout.
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - `objc_classify`: non-struct `f` clears only `all_double`, `d` clears
//!   only `all_float`, every other scalar clears neither (but is not
//!   `scalar_fp`). A struct with no `=` in the rest of the encoding is
//!   non-HFA with `fp_leaves == 0` and *both* `all_*` still set. A scalar
//!   FP field clears `all_double` iff the field's first post-quals byte
//!   is `f`, else clears `all_float`. Any non-HFA, non-FP leaf (pointer,
//!   array, int…) clears HFA and both `all_*`. `}` terminates the field
//!   loop; quoted field names and leading digits (bitfield codes,
//!   frame offsets) are skipped per field. `strchr(p,'=')` in C searches
//!   past the closing `}` into later arguments — preserved here.
//! - HFA struct ≤16B: leaves are first packed into a 16-byte scratch
//!   (floats at 4B stride, doubles at 8B), then placed *one eightbyte per
//!   xmm register* (SysV, C comment at `hostcall.c:1298`), and the full
//!   struct is mirrored into the stack-argument bytes. HFA >16B: leaves
//!   packed into 256B scratch, first two 16B chunks go to xmm registers
//!   as packed __int128s, and the full (≤256B) struct copy also goes on
//!   the stack; if fewer than `slots` fp registers remain, only the
//!   stack copy happens. In both cases `fp_src` advances by `fp_leaves`
//!   guest vector registers regardless of host-side placement.
//! - GP structs ≤16B occupy `ceil(size/8)` GP slots; structs >16B pass
//!   the by-reference pointer through in a single GP slot (Darwin
//!   arm64 invisible reference == SysV MEMORY pointer); scalar FP args
//!   take one guest v-lane (low 64 bits) per arg, `f` included.
//! - Guest GP source order is `cpu.x[2..8]` then guest stack slots from
//!   `cpu.sp` (`gp_src < 8 ? cpu.x[gp_src++] : gs[gs_idx++]`); guest FP
//!   source is `cpu.v[fp_src++]` low lanes.
//! - Varargs tail (`…`): remaining guest GP regs `x[gp_src..8]` are
//!   pushed (GP then stack), then remaining guest FP low lanes
//!   `v[fp_src..8]` fill fp regs with *no* stack overflow for FP.
//! - `use_sret` (SysV): true if the import name contains `_stret`, or the
//!   return is a struct with size >16, or a non-HFA struct with any FP
//!   leaves (mixed FP+GP = MEMORY class), or a non-HFA struct of size
//!   >8 (GP pair, which would need an rdx capture the host-call ABI
//!   does not provide). Then gp[0] is a 512-byte zeroed temp buffer and
//!   the call goes through `objc_msgSend_stret` when resolved.
//! - Return distribution after `use_sret`: HFA → per-leaf v regs
//!   (floats/doubles, high lanes zeroed, ≤4 leaves), `x0 = 0`; struct
//!   ≤16B → `x0` always, `x1` only if size >8; struct >16B non-HFA →
//!   copy `min(size,512)` bytes to the guest `x8` buffer and `x0 = x8`
//!   (even when x8 was 0). Without `use_sret`: `x0 = r`, then `f` →
//!   v0 low32/high zero, `d` → v0 low64/high zero, HFA ≤16B → fpout's
//!   16 bytes into v0; anything else leaves v regs untouched.
//! - Every handled path ends `pc = strip_pac(cpu.x[30])` and returns
//!   true; `!objc_rt_init()`, null selector, null registered selector,
//!   and null type encoding return false with cpu untouched.
//!
//! TODOs / integration notes:
//! - The guest-native branch of `try_msgsend` (`hostcall.c:1136-1240`:
//!   guest IMP dispatch, guest alloc/new, NSObject fallbacks) is *not*
//!   ported here — it belongs to the guest-dispatch slice. It can hand
//!   this path a `guest_host_meth` (the `goto host_dispatch` at
//!   `hostcall.c:1208`); `try_msgsend_host` takes it and skips the
//!   method lookup exactly as `if (!meth && is_super) ... else if (!meth)`
//!   does in C. Entry gating on "receiver is not guest-defined" stays
//!   with the caller/dispatcher.
//! - `guest_obj_like` (`hostcall.c:747`) and `tl_proxy_for`
//!   (`hostcall.c:732`) are `static` in C; here they are injected via
//!   `MsgSendHostHooks`. `MsgSendHostHooks::without_proxies` is the
//!   identity default until the proxy slice lands — that changes the
//!   `hostcall.c:1357-1358` substitution, flagged here deliberately.
//! - C reads guest stack args by direct load through `(uint64_t*)sp`;
//!   this port routes them through the injected `rd_mem` (validated,
//!   exits on fault) — same values for valid guest stacks.
//! - C's `selbuf[512]` tail past byte 500 is uninitialised stack except
//!   the forced NUL at [511]; the port caps the selector at 500 bytes
//!   and NUL-terminates there. Quirk not preserved.
//! - `structbuf[1024]` (`hostcall.c:1279`) is dead in C; omitted.
//! - `fp_src` in C indexes `cpu.v[32]` unchecked (defined to 31, UB
//!   beyond); the port returns 0 past 31 instead of reading garbage.
//! - Trace (`g_trace_imports`) is reduced to the HFA>16 arg dump, the
//!   msgSend summary line, and the sret dump, via the hook flag.
//! - Merge local `Cpu`/`CPU`/`strip_pac` with slices 01/54; the
//!   `#[cfg(test)]` stubs for the C externs must be dropped at
//!   integration. `tl_host_call_fp`'s `unsigned __int128*` is modelled
//!   as `*mut u128` (same LP64 layout as the assembly in host_call.s).

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// `tl.h:54` — validated guest-memory read (sizes 1,2,4,8).
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `tl.h:57` — conditional PAC strip (see slice 54).
    fn strip_pac_impl(a: u64) -> u64;
    /// `tl.h:28` — host call with GP args + guest stack words (assembly).
    fn tl_host_call(
        fn_ptr: *mut c_void,
        a0: i64,
        a1: i64,
        a2: i64,
        a3: i64,
        a4: i64,
        a5: i64,
        stack_args: *mut u64,
        n_stack: i64,
    ) -> i64;
    /// `tl.h:30` — host call with GP + FP (`__int128`) args and fp-out.
    fn tl_host_call_fp(
        fn_ptr: *mut c_void,
        a0: i64,
        a1: i64,
        a2: i64,
        a3: i64,
        a4: i64,
        a5: i64,
        fp_bits: *mut u128,
        nfp: i64,
        stack_args: *mut u64,
        n_stack: i64,
        fp_out: *mut u128,
    ) -> i64;
    /// libc `dlopen`/`dlsym` (Darwin flags: RTLD_NOW=0x2, RTLD_GLOBAL=0x8).
    fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// `strip_pac` (`tl.h:58` inline forwarding to `strip_pac_impl`).
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    // SAFETY: plain integer argument, as in C.
    unsafe { strip_pac_impl(a) }
}

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`. `v` is the C `v[32][2]` (two u64 lanes
/// per vector register, lane 0 = low). A fresh value is all-zero,
/// matching the zero-initialised C thread-local.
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
    pub v: [[u64; 2]; 32],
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
            v: [[0; 2]; 32],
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
// objc runtime handles: function-pointer typedefs (hostcall.c:233-267,
// subset) + lazy dlopen init (hostcall.c:286-313)
// ---------------------------------------------------------------------------

pub type SelRegisterNameFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
pub type ObjectGetClassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
pub type GetMethodFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
pub type GetTypeEncodingFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
pub type SizeAndAlignmentFn =
    unsafe extern "C" fn(*const c_char, *mut usize, *mut usize) -> *const c_char;
pub type ClassIsMetaClassFn = unsafe extern "C" fn(*mut c_void) -> u8;

/// The resolved libobjc/CoreFoundation entry points (`p_*_fn` in C).
/// The five fields C requires for `objc_rt_ready` are plain fn pointers;
/// the rest are optional exactly so a missing symbol stays inert instead
/// of becoming a null call (C calls `p_getcls_fn` unguarded — see TODOs
/// in the header; behaviour is unchanged whenever symbols resolve).
unsafe impl Send for ObjcRuntime {}
unsafe impl Sync for ObjcRuntime {}
pub struct ObjcRuntime {
    pub sel_register_name: SelRegisterNameFn,
    pub object_get_class: ObjectGetClassFn,
    pub get_instance_method: Option<GetMethodFn>,
    pub get_class_method: Option<GetMethodFn>,
    pub get_type_encoding: GetTypeEncodingFn,
    pub size_and_alignment: SizeAndAlignmentFn,
    pub class_is_meta_class: Option<ClassIsMetaClassFn>,
    /// `objc_msgSend_stret` as a raw pointer: C only compares/passes it
    /// to `tl_host_call_fp`; it is never called through a Rust fn type.
    pub objc_msg_send_stret: *mut c_void,
}

static LIBOBJC_PATH: &[u8] = b"/usr/lib/libobjc.A.dylib\0";
static CORE_FOUNDATION_PATH: &[u8] =
    b"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation\0";
const RTLD_NOW: c_int = 0x2;
const RTLD_GLOBAL: c_int = 0x8;

/// `objc_rt_init` (`hostcall.c:287-313`): try once, remember the outcome.
/// Returns true iff the runtime is ready (the five required symbols).
pub fn objc_rt_init() -> bool {
    objc_rt().is_some()
}

fn objc_rt() -> Option<&'static ObjcRuntime> {
    static RT: OnceLock<Option<ObjcRuntime>> = OnceLock::new();
    // OnceLock mirrors `objc_rt_tried`: a failed load is never retried.
    RT.get_or_init(load_objc_runtime).as_ref()
}

fn load_objc_runtime() -> Option<ObjcRuntime> {
    // SAFETY: all pointers are NUL-terminated static strings; dlsym
    // results are checked non-null before transmute to fn pointers.
    unsafe {
        let lo = dlopen(
            LIBOBJC_PATH.as_ptr().cast::<c_char>(),
            RTLD_NOW | RTLD_GLOBAL,
        );
        if lo.is_null() {
            return None;
        }
        let cf = dlopen(
            CORE_FOUNDATION_PATH.as_ptr().cast::<c_char>(),
            RTLD_NOW | RTLD_GLOBAL,
        );
        let sym = |handle: *mut c_void, name: &[u8]| -> *mut c_void {
            if handle.is_null() {
                ptr::null_mut()
            } else {
                // SAFETY: handle/name from the static strings above.
                unsafe { dlsym(handle, name.as_ptr().cast::<c_char>()) }
            }
        };
        let p_sel_register = sym(lo, b"sel_registerName\0");
        let p_object_get_class = sym(lo, b"object_getClass\0");
        let p_getinst = sym(lo, b"class_getInstanceMethod\0");
        let p_getcls = sym(lo, b"class_getClassMethod\0");
        let p_getenc = sym(lo, b"method_getTypeEncoding\0");
        let p_sizealign = sym(cf, b"NSGetSizeAndAlignment\0");
        let p_stret = sym(lo, b"objc_msgSend_stret\0");
        let p_ismeta = sym(lo, b"class_isMetaClass\0");
        // C readiness (`hostcall.c:311`): these five, and no others.
        if p_sel_register.is_null()
            || p_object_get_class.is_null()
            || p_getinst.is_null()
            || p_getenc.is_null()
            || p_sizealign.is_null()
        {
            return None;
        }
        let opt_fn = |p: *mut c_void| -> Option<GetMethodFn> {
            if p.is_null() {
                None
            } else {
                // SAFETY: p is a non-null dlsym result (checked above).
                Some(unsafe { std::mem::transmute::<*mut c_void, GetMethodFn>(p) })
            }
        };
        Some(ObjcRuntime {
            sel_register_name: std::mem::transmute::<*mut c_void, SelRegisterNameFn>(
                p_sel_register,
            ),
            object_get_class: std::mem::transmute::<*mut c_void, ObjectGetClassFn>(
                p_object_get_class,
            ),
            get_instance_method: opt_fn(p_getinst),
            get_class_method: opt_fn(p_getcls),
            get_type_encoding: std::mem::transmute::<*mut c_void, GetTypeEncodingFn>(p_getenc),
            size_and_alignment: std::mem::transmute::<*mut c_void, SizeAndAlignmentFn>(
                p_sizealign,
            ),
            class_is_meta_class: if p_ismeta.is_null() {
                None
            } else {
                Some(
                    std::mem::transmute::<*mut c_void, ClassIsMetaClassFn>(p_ismeta),
                )
            },
            objc_msg_send_stret: p_stret,
        })
    }
}

/// `tl_recv_is_class` (`hostcall.c:281-285`): is `recv` a metaclass?
/// False when either runtime fn is missing, as in C.
pub fn tl_recv_is_class(recv: u64, rt: &ObjcRuntime) -> bool {
    let Some(is_meta) = rt.class_is_meta_class else {
        return false;
    };
    // SAFETY: recv is a guest/host class pointer as at the C call sites.
    let cls = unsafe { (rt.object_get_class)(recv as *mut c_void) };
    !cls.is_null() && unsafe { is_meta(cls) } != 0
}

fn call_get_method(
    f: Option<GetMethodFn>,
    cls: *mut c_void,
    sel: *mut c_void,
) -> *mut c_void {
    match f {
        // SAFETY: resolved libobjc entry points, called as in C.
        Some(f) => unsafe { f(cls, sel) },
        None => ptr::null_mut(),
    }
}

// ---------------------------------------------------------------------------
// Type-encoding parsing (hostcall.c:314-349)
// ---------------------------------------------------------------------------

/// Byte at `i`, or 0 past the end — the NUL terminator C reads through.
#[inline]
pub fn byte_at(bytes: &[u8], i: usize) -> u8 {
    bytes.get(i).copied().unwrap_or(0)
}

/// `objc_skip_quals` (`hostcall.c:314`): skip `"rnNoORV"`.
pub fn objc_skip_quals(bytes: &[u8], mut pos: usize) -> usize {
    while matches!(byte_at(bytes, pos), b'r' | b'n' | b'N' | b'o' | b'O' | b'R' | b'V') {
        pos += 1;
    }
    pos
}

/// `objc_skip_digits` (`hostcall.c:315`).
pub fn objc_skip_digits(bytes: &[u8], mut pos: usize) -> usize {
    while byte_at(bytes, pos).is_ascii_digit() {
        pos += 1;
    }
    pos
}

/// `objc_type_end` (`hostcall.c:316-323`): end offset (exclusive) of the
/// type at `pos`. Braces/brackets scan with their own depth counter
/// only (the other bracket kind is inert inside); `^` recurses into the
/// pointee; `"..."` quoted names end at the closing quote.
pub fn objc_type_end(bytes: &[u8], pos: usize) -> usize {
    let mut p = objc_skip_quals(bytes, pos);
    if byte_at(bytes, p) == 0 {
        return p;
    }
    let open = byte_at(bytes, p);
    if open == b'{' || open == b'[' {
        let close = if open == b'{' { b'}' } else { b']' };
        let mut depth = 0i32;
        while byte_at(bytes, p) != 0 {
            let c = byte_at(bytes, p);
            if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
                if depth == 0 {
                    p += 1;
                    break;
                }
            }
            p += 1;
        }
        return p;
    }
    if open == b'^' {
        return objc_type_end(bytes, p + 1);
    }
    if open == b'"' {
        p += 1;
        while byte_at(bytes, p) != 0 && byte_at(bytes, p) != b'"' {
            p += 1;
        }
        if byte_at(bytes, p) != 0 {
            p += 1;
        }
        return p;
    }
    p + 1
}

/// `ObjCType` (`hostcall.c:324`). C `memset`s it to 0 then sets
/// `all_double = all_float = 1`; the `Default` here reproduces that
/// exact starting state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjCType {
    pub is_struct: bool,
    pub is_fp_hfa: bool,
    pub scalar_fp: bool,
    pub fp_leaves: u32,
    pub all_double: bool,
    pub all_float: bool,
    pub size: usize,
}

impl Default for ObjCType {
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

/// `objc_classify` (`hostcall.c:325-349`) over a byte slice, with the
/// `NSGetSizeAndAlignment` size lookup injected as `size_of` (called on
/// the suffix starting at the (quals-skipped) type — exactly the
/// pointer C passes, trailing encoding included). Recursive for nested
/// struct fields.
pub fn objc_classify_with(
    bytes: &[u8],
    pos: usize,
    size_of: &dyn Fn(&[u8]) -> usize,
) -> ObjCType {
    let mut ti = ObjCType::default();
    let p = objc_skip_quals(bytes, pos);
    ti.size = size_of(&bytes[p.min(bytes.len())..]);
    let first = byte_at(bytes, p);
    if first != b'{' {
        ti.scalar_fp = first == b'f' || first == b'd';
        if first == b'f' {
            ti.all_double = false;
        } else if first == b'd' {
            ti.all_float = false;
        }
        return ti;
    }
    ti.is_struct = true;
    ti.is_fp_hfa = true;
    // C: `eq = strchr(p,'=')` — searches the whole remaining string.
    let Some(eq_rel) = bytes[p..].iter().position(|&c| c == b'=') else {
        ti.is_fp_hfa = false;
        return ti;
    };
    let mut f = p + eq_rel + 1;
    while byte_at(bytes, f) != 0 && byte_at(bytes, f) != b'}' {
        f = objc_skip_digits(bytes, objc_skip_quals(bytes, f));
        if byte_at(bytes, f) == b'}' {
            break;
        }
        if byte_at(bytes, f) == b'"' {
            f += 1;
            while byte_at(bytes, f) != 0 && byte_at(bytes, f) != b'"' {
                f += 1;
            }
            if byte_at(bytes, f) != 0 {
                f += 1;
            }
            continue;
        }
        if byte_at(bytes, f) == 0 || byte_at(bytes, f) == b'}' {
            break;
        }
        let sub = objc_classify_with(bytes, f, size_of);
        if sub.is_struct {
            if !sub.is_fp_hfa {
                ti.is_fp_hfa = false;
            }
            ti.fp_leaves += sub.fp_leaves;
            ti.all_double &= sub.all_double;
            ti.all_float &= sub.all_float;
        } else if sub.scalar_fp {
            ti.fp_leaves += 1;
            // C tests `f[0]` (the field's first byte after quals/digits).
            if byte_at(bytes, f) == b'f' {
                ti.all_double = false;
            } else {
                ti.all_float = false;
            }
        } else {
            ti.is_fp_hfa = false;
            ti.all_double = false;
            ti.all_float = false;
        }
        f = objc_type_end(bytes, f);
    }
    if ti.fp_leaves == 0 {
        ti.is_fp_hfa = false;
    }
    ti
}

/// Production size lookup: `NSGetSizeAndAlignment(suffix, &sz, NULL)`.
/// # Safety: `f` must be the resolved CoreFoundation entry point.
unsafe fn nsget_size(suffix: &[u8], f: SizeAndAlignmentFn) -> usize {
    // Suffixes come from C strings and contain no interior NUL.
    let cs = CString::new(suffix).unwrap_or_default();
    let mut sz: usize = 0;
    unsafe {
        f(cs.as_ptr(), &mut sz, ptr::null_mut());
    }
    sz
}

/// `objc_classify` against the lazily loaded runtime (`hostcall.c:325`
/// with the global `p_sizealign_fn`). Callers gate on `objc_rt_init()`
/// as in C; with no runtime this yields the zero-size default. The
/// pointer must be a NUL-terminated type encoding.
pub unsafe fn objc_classify(ptr: *const c_char) -> ObjCType {
    match objc_rt() {
        Some(rt) => {
            // SAFETY: caller guarantees a valid C string at `ptr`.
            let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes();
            let size_of = |suffix: &[u8]| -> usize {
                // SAFETY: rt.size_and_alignment came from dlsym.
                unsafe { nsget_size(suffix, rt.size_and_alignment) }
            };
            objc_classify_with(bytes, 0, &size_of)
        }
        None => ObjCType::default(),
    }
}

// ---------------------------------------------------------------------------
// SysV return classification for sret (hostcall.c:1266-1275)
// ---------------------------------------------------------------------------

/// Whether the host call must go through a hidden sret pointer +
/// `objc_msgSend_stret` + temp buffer (`use_sret` in C).
pub fn sysv_use_sret(rti: &ObjCType, is_stret: bool) -> bool {
    let mut use_sret = is_stret;
    if rti.is_struct {
        if rti.size > 16 {
            use_sret = true;
        } else if !rti.is_fp_hfa && rti.fp_leaves > 0 {
            // Mixed FP+GP struct: MEMORY class on SysV.
            use_sret = true;
        } else if !rti.is_fp_hfa && rti.size > 8 {
            // GP pair: the host-call ABI cannot capture rdx.
            use_sret = true;
        }
    }
    use_sret
}

// ---------------------------------------------------------------------------
// Argument marshaling (hostcall.c:1276-1358)
// ---------------------------------------------------------------------------

/// The marshaled host-call arguments (`gp[6]`, `fp[8]`, `stackbytes`).
#[derive(Clone, Copy, Debug)]
pub struct MarshaledArgs {
    pub gp: [u64; 6],
    pub fp: [u128; 8],
    pub fp_dst: usize,
    pub stackbytes: [u8; 512],
    pub nsb: usize,
}

impl MarshaledArgs {
    pub const fn new() -> Self {
        Self {
            gp: [0; 6],
            fp: [0; 8],
            fp_dst: 0,
            stackbytes: [0; 512],
            nsb: 0,
        }
    }
}

/// GP-or-stack placement (`hostcall.c:1342` et al.): fill gp regs, else stack.
fn push_gp(
    gp: &mut [u64; 6],
    gp_dst: &mut usize,
    stackbytes: &mut [u8; 512],
    nsb: &mut usize,
    v: u64,
) {
    if *gp_dst < 6 {
        gp[*gp_dst] = v;
        *gp_dst += 1;
    } else if *nsb + 8 <= 512 {
        stackbytes[*nsb..*nsb + 8].copy_from_slice(&v.to_le_bytes());
        *nsb += 8;
    }
    // else: C drops the value (the source index has already advanced).
}

/// Copy `src` onto the stack-argument bytes, advancing `nsb` aligned
/// to 8, iff it fits entirely — the HFA mirror copies in C.
fn push_stack_copy(stackbytes: &mut [u8; 512], nsb: &mut usize, src: &[u8]) {
    if *nsb + src.len() <= 512 {
        stackbytes[*nsb..*nsb + src.len()].copy_from_slice(src);
        *nsb += (src.len() + 7) & !7;
    }
}

/// Next guest GP arg: `cpu.x[gp_src++]` while `gp_src < 8`, else guest
/// stack slot `gs[gs_idx++]` (here via `rd_mem(sp + 8*idx, 8)`).
fn next_guest_gp(
    cpu: &Cpu,
    gp_src: &mut usize,
    gs_idx: &mut usize,
    rd_mem: &dyn Fn(u64, c_int) -> u64,
) -> u64 {
    if *gp_src < 8 {
        let v = cpu.x[*gp_src];
        *gp_src += 1;
        v
    } else {
        let v = (rd_mem)(cpu.sp.wrapping_add((*gs_idx as u64) * 8), 8);
        *gs_idx += 1;
        v
    }
}

/// Low lane of guest vector register `idx`. C reads `cpu.v[idx][0]`
/// unchecked over a 32-entry array; the port yields 0 past 31.
fn guest_v_lo(cpu: &Cpu, idx: usize) -> u64 {
    if idx < 32 {
        cpu.v[idx][0]
    } else {
        0
    }
}

fn get_u64_le(bytes: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&bytes[off..off + 8]);
    u64::from_le_bytes(b)
}

fn get_u32_le(bytes: &[u8], off: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&bytes[off..off + 4]);
    u32::from_le_bytes(b)
}

/// Marshal the explicit arguments of a host `objc_msgSend` call
/// (`hostcall.c:1280-1355`): `enc[pos..]` is the argument type list
/// (self/`_cmd` already skipped by the caller), `recv`/`hsel` fill the
/// GP slots after the optional sret pointer at `sret_addr`.
/// `size_of` is the `NSGetSizeAndAlignment` lookup; guest stack slots
/// are read through `rd_mem`. `trace` enables the HFA>16 arg dump.
pub fn marshal_host_args(
    cpu: &Cpu,
    enc: &[u8],
    mut p: usize,
    recv: u64,
    hsel: u64,
    use_sret: bool,
    sret_addr: u64,
    size_of: &dyn Fn(&[u8]) -> usize,
    rd_mem: &dyn Fn(u64, c_int) -> u64,
    trace: bool,
) -> MarshaledArgs {
    let mut m = MarshaledArgs::new();
    let mut gp_dst = 0usize;
    if use_sret {
        m.gp[gp_dst] = sret_addr;
        gp_dst += 1;
    }
    m.gp[gp_dst] = recv;
    gp_dst += 1;
    m.gp[gp_dst] = hsel;
    gp_dst += 1;

    let mut gp_src = 2usize;
    let mut gs_idx = 0usize;
    let mut fp_src = 0usize;
    let mut fp_dst = 0usize;
    let mut varargs = false;

    while byte_at(enc, p) != 0 {
        p = objc_skip_digits(enc, objc_skip_quals(enc, p));
        if byte_at(enc, p) == 0 {
            break;
        }
        if byte_at(enc, p) == b'.' {
            varargs = true;
            break;
        }
        let ti = objc_classify_with(enc, p, size_of);
        let tend = objc_type_end(enc, p);

        if ti.is_struct && ti.is_fp_hfa {
            if ti.size <= 16 {
                // Pack leaves into a 16-byte scratch, then one
                // eightbyte per xmm register (low 64 bits), plus a
                // full-size mirror copy on the stack.
                let mut srcb = [0u8; 16];
                let leaves = ti.fp_leaves as usize;
                if ti.all_float && !ti.all_double {
                    for k in 0..leaves {
                        let fv = guest_v_lo(cpu, fp_src + k) as u32;
                        if k * 4 + 4 <= 16 {
                            srcb[k * 4..k * 4 + 4]
                                .copy_from_slice(&fv.to_le_bytes());
                        }
                    }
                } else {
                    for k in 0..leaves {
                        let dv = guest_v_lo(cpu, fp_src + k);
                        if k * 8 + 8 <= 16 {
                            srcb[k * 8..k * 8 + 8]
                                .copy_from_slice(&dv.to_le_bytes());
                        }
                    }
                }
                fp_src += leaves;
                let slots = (ti.size + 7) / 8;
                for s2 in 0..slots {
                    if fp_dst >= 8 {
                        break;
                    }
                    m.fp[fp_dst] = get_u64_le(&srcb, s2 * 8) as u128;
                    fp_dst += 1;
                }
                push_stack_copy(&mut m.stackbytes, &mut m.nsb, &srcb[..ti.size]);
            } else {
                // HFA >16B: first two 16B chunks packed into xmm regs,
                // full struct copy (≤256B) also on the stack.
                let mut srcb = [0u8; 256];
                let cpsz = ti.size.min(256);
                let leaves = ti.fp_leaves as usize;
                if ti.all_float && !ti.all_double {
                    for k in 0..leaves {
                        let fv = guest_v_lo(cpu, fp_src) as u32;
                        fp_src += 1;
                        if k * 4 + 4 <= cpsz {
                            srcb[k * 4..k * 4 + 4]
                                .copy_from_slice(&fv.to_le_bytes());
                        }
                    }
                } else {
                    for k in 0..leaves {
                        let dv = guest_v_lo(cpu, fp_src);
                        fp_src += 1;
                        if k * 8 + 8 <= cpsz {
                            srcb[k * 8..k * 8 + 8]
                                .copy_from_slice(&dv.to_le_bytes());
                        }
                    }
                }
                if trace {
                    let mut dv = [0f64; 4];
                    for (k, slot) in dv.iter_mut().enumerate() {
                        if k * 8 < cpsz {
                            *slot = f64::from_bits(get_u64_le(&srcb, k * 8));
                        }
                    }
                    eprintln!(
                        "tl-run: HFA>16 arg size={} leaves={} vals={} {} {} {}",
                        ti.size, ti.fp_leaves, dv[0], dv[1], dv[2], dv[3]
                    );
                }
                let mut slots = (ti.size + 15) / 16;
                if slots > 2 {
                    slots = 2;
                }
                if fp_dst + slots <= 8 {
                    for s2 in 0..slots {
                        let mut b = [0u8; 16];
                        b.copy_from_slice(&srcb[s2 * 16..s2 * 16 + 16]);
                        m.fp[fp_dst] = u128::from_le_bytes(b);
                        fp_dst += 1;
                    }
                    push_stack_copy(
                        &mut m.stackbytes,
                        &mut m.nsb,
                        &srcb[..cpsz],
                    );
                } else {
                    push_stack_copy(
                        &mut m.stackbytes,
                        &mut m.nsb,
                        &srcb[..cpsz],
                    );
                }
            }
        } else if !ti.is_struct && ti.scalar_fp {
            let v = guest_v_lo(cpu, fp_src);
            fp_src += 1;
            if fp_dst < 8 {
                m.fp[fp_dst] = v as u128;
                fp_dst += 1;
            } else if m.nsb + 8 <= 512 {
                m.stackbytes[m.nsb..m.nsb + 8]
                    .copy_from_slice(&v.to_le_bytes());
                m.nsb += 8;
            }
        } else if ti.is_struct && ti.size <= 16 {
            // GP struct: one GP slot per eightbyte.
            let slots = (ti.size + 7) / 8;
            for _ in 0..slots {
                let v = next_guest_gp(cpu, &mut gp_src, &mut gs_idx, rd_mem);
                push_gp(&mut m.gp, &mut gp_dst, &mut m.stackbytes, &mut m.nsb, v);
            }
        } else if ti.is_struct {
            // Large struct by invisible reference: the guest GP slot
            // already holds the pointer; pass it through unchanged.
            let pv = next_guest_gp(cpu, &mut gp_src, &mut gs_idx, rd_mem);
            push_gp(&mut m.gp, &mut gp_dst, &mut m.stackbytes, &mut m.nsb, pv);
        } else {
            let v = next_guest_gp(cpu, &mut gp_src, &mut gs_idx, rd_mem);
            push_gp(&mut m.gp, &mut gp_dst, &mut m.stackbytes, &mut m.nsb, v);
        }
        p = tend;
    }

    if varargs {
        // Remaining guest GP regs (gp_src < 8 is the loop guard itself,
        // so the C ternary's stack branch is unreachable here), then
        // remaining guest FP low lanes — with no FP stack overflow.
        while gp_src < 8 {
            let v = next_guest_gp(cpu, &mut gp_src, &mut gs_idx, rd_mem);
            push_gp(&mut m.gp, &mut gp_dst, &mut m.stackbytes, &mut m.nsb, v);
        }
        while fp_src < 8 && fp_dst < 8 {
            m.fp[fp_dst] = guest_v_lo(cpu, fp_src) as u128;
            fp_dst += 1;
            fp_src += 1;
        }
    }

    m.fp_dst = fp_dst;
    m
}

/// Guest-object → host-proxy substitution (`hostcall.c:1357-1358`):
/// GP slots 2..6 and every stack word that `guest_obj_like` accepts
/// are replaced by `proxy_for`'s result when non-null.
pub fn apply_guest_proxies(
    m: &mut MarshaledArgs,
    guest_obj_like: &dyn Fn(u64) -> bool,
    proxy_for: &dyn Fn(u64) -> u64,
) {
    for i in 2..6 {
        if guest_obj_like(m.gp[i]) {
            let px = proxy_for(m.gp[i]);
            if px != 0 {
                m.gp[i] = px;
            }
        }
    }
    let mut off = 0usize;
    while off + 8 <= m.nsb {
        let w = get_u64_le(&m.stackbytes, off);
        if guest_obj_like(w) {
            let px = proxy_for(w);
            if px != 0 {
                m.stackbytes[off..off + 8].copy_from_slice(&px.to_le_bytes());
            }
        }
        off += 8;
    }
}

// ---------------------------------------------------------------------------
// Return distribution (hostcall.c:1362-1386)
// ---------------------------------------------------------------------------

/// Distribute the `use_sret` temp-buffer result to guest registers
/// (`hostcall.c:1365-1378`). The >16B non-HFA case copies into the
/// guest `x8` buffer by raw pointer, exactly as C's `memcpy`.
pub fn distribute_sret_return(cpu: &mut Cpu, rti: &ObjCType, sret_tmp: &[u8; 512]) {
    if rti.is_fp_hfa {
        let leaves = (rti.fp_leaves as usize).min(4);
        if rti.all_float && !rti.all_double {
            for li in 0..leaves {
                cpu.v[li][0] = get_u32_le(sret_tmp, li * 4) as u64;
                cpu.v[li][1] = 0;
            }
        } else {
            for li in 0..leaves {
                cpu.v[li][0] = get_u64_le(sret_tmp, li * 8);
                cpu.v[li][1] = 0;
            }
        }
        cpu.x[0] = 0;
    } else if rti.size <= 16 {
        cpu.x[0] = get_u64_le(sret_tmp, 0);
        if rti.size > 8 {
            cpu.x[1] = get_u64_le(sret_tmp, 8);
        }
    } else {
        if cpu.x[8] != 0 {
            let n = rti.size.min(512);
            // SAFETY: cpu.x[8] is the guest sret buffer pointer the
            // caller installed for this return, as in C's memcpy.
            unsafe {
                ptr::copy_nonoverlapping(
                    sret_tmp.as_ptr(),
                    cpu.x[8] as *mut u8,
                    n,
                );
            }
        }
        cpu.x[0] = cpu.x[8];
    }
}

/// Distribute a register return (`hostcall.c:1379-1386`): `x0 = r`
/// always; FP scalar returns come from the `fpout` capture; an HFA
/// struct ≤16B copies fpout's 16 bytes into v0. `retcopy` is the
/// (≤255B) return-type substring; like C it is re-classified here.
pub fn distribute_register_return(
    cpu: &mut Cpu,
    r: i64,
    fpout: u128,
    retcopy: &[u8],
    size_of: &dyn Fn(&[u8]) -> usize,
) {
    cpu.x[0] = r as u64;
    let rti = objc_classify_with(retcopy, 0, size_of);
    let rc = objc_skip_quals(retcopy, 0);
    if !rti.is_struct && byte_at(retcopy, rc) == b'f' {
        cpu.v[0][0] = fpout as u32 as u64;
        cpu.v[0][1] = 0;
    } else if !rti.is_struct && byte_at(retcopy, rc) == b'd' {
        cpu.v[0][0] = fpout as u64;
        cpu.v[0][1] = 0;
    } else if rti.is_struct && rti.is_fp_hfa && rti.size <= 16 {
        let b = fpout.to_le_bytes();
        cpu.v[0][0] = get_u64_le(&b, 0);
        cpu.v[0][1] = get_u64_le(&b, 8);
    }
    // else: C leaves the vector registers untouched.
}

// ---------------------------------------------------------------------------
// try_msgsend, host path (hostcall.c:1123-1134 + 1241-1389)
// ---------------------------------------------------------------------------

/// Guest hooks the port cannot supply itself (see header TODOs):
/// validated guest reads, trace flag, and the proxy substitution
/// predicates from `hostcall.c:732-763`.
pub struct MsgSendHostHooks<'a> {
    pub rd_mem: &'a dyn Fn(u64, c_int) -> u64,
    pub trace_imports: bool,
    pub guest_obj_like: &'a dyn Fn(u64) -> bool,
    pub proxy_for: &'a dyn Fn(u64) -> u64,
}

fn production_rd_mem(addr: u64, size: c_int) -> u64 {
    // SAFETY: the C guest-memory reader, as at every C call site.
    unsafe { rd_mem(addr, size) }
}

fn no_obj_like(_v: u64) -> bool {
    false
}

fn no_proxy(_v: u64) -> u64 {
    0
}

impl<'a> MsgSendHostHooks<'a> {
    /// Production `rd_mem` with proxy substitution disabled (identity),
    /// until slices for `guest_obj_like`/`tl_proxy_for` are wired in.
    pub fn without_proxies(trace_imports: bool) -> Self {
        Self {
            rd_mem: &production_rd_mem,
            trace_imports,
            guest_obj_like: &no_obj_like,
            proxy_for: &no_proxy,
        }
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Skip the (self, _cmd) pair in an encoding (`hostcall.c:1265`):
/// digits + quals then one type, twice, stopping at end.
fn skip_self_cmd(enc: &[u8], mut p: usize) -> usize {
    for _ in 0..2 {
        p = objc_skip_digits(enc, objc_skip_quals(enc, p));
        if byte_at(enc, p) == 0 {
            break;
        }
        p = objc_type_end(enc, p);
    }
    p
}

/// Port of the host path of `try_msgsend` (`hostcall.c:1123-1389`).
///
/// `name` is the import name bytes (`objc_msgSend`, `objc_msgSend_stret`,
/// `objc_msgSendSuper`, … — `_stret`/`Super` substrings select the
/// variants, as in C). `fn_ptr` is the resolved import host function.
/// `guest_host_meth` is the method the guest-dispatch branch already
/// resolved on a host superclass (`goto host_dispatch` at
/// `hostcall.c:1208`), or null from the pure-host entry.
///
/// Returns true when handled (cpu.pc already advanced past the LR),
/// false to fall through to the generic import dispatch.
pub fn try_msgsend_host(
    cpu: &mut Cpu,
    name: &[u8],
    fn_ptr: *mut c_void,
    guest_host_meth: *mut c_void,
    hooks: &MsgSendHostHooks,
) -> bool {
    let is_stret = contains_subslice(name, b"_stret");
    let is_super = contains_subslice(name, b"Super");
    let Some(rt) = objc_rt() else {
        return false;
    };
    let recv = if is_super {
        (hooks.rd_mem)(cpu.x[0], 8)
    } else {
        cpu.x[0]
    };
    let selguest = cpu.x[1];
    if selguest == 0 {
        return false;
    }
    // Selector name: up to 500 bytes via rd_mem(...,1), NUL-terminated.
    let mut selbuf: Vec<u8> = Vec::new();
    for i in 0..500u64 {
        let c = (hooks.rd_mem)(selguest.wrapping_add(i), 1) as u8;
        if c == 0 {
            break;
        }
        selbuf.push(c);
    }
    let sel_cs = CString::new(selbuf).unwrap_or_default();
    // SAFETY: sel_registerName from the loaded runtime.
    let hsel = unsafe { (rt.sel_register_name)(sel_cs.as_ptr()) };
    if hsel.is_null() {
        return false;
    }
    if recv == 0 {
        cpu.x[0] = 0;
        cpu.pc = strip_pac(cpu.x[30]);
        return true;
    }

    // host_dispatch: method lookup (hostcall.c:1242-1252).
    let mut meth = guest_host_meth;
    if meth.is_null() && is_super {
        let sup = (hooks.rd_mem)(cpu.x[0].wrapping_add(8), 8) as *mut c_void;
        meth = call_get_method(rt.get_instance_method, sup, hsel);
        if meth.is_null() {
            meth = call_get_method(rt.get_class_method, sup, hsel);
        }
        if meth.is_null() && tl_recv_is_class(recv, rt) {
            meth = call_get_method(rt.get_class_method, recv as *mut c_void, hsel);
        }
    } else if meth.is_null() {
        // SAFETY: object_getClass from the loaded runtime.
        let cls = unsafe { (rt.object_get_class)(recv as *mut c_void) };
        if !cls.is_null() {
            meth = call_get_method(rt.get_instance_method, cls, hsel);
            if meth.is_null() {
                meth = call_get_method(rt.get_class_method, cls, hsel);
            }
        }
        if meth.is_null() && tl_recv_is_class(recv, rt) {
            meth = call_get_method(rt.get_class_method, recv as *mut c_void, hsel);
        }
    }

    if meth.is_null() {
        // No encoding to drive marshaling: forward the first four
        // guest GP args and 8 guest stack words verbatim.
        // SAFETY: tl_host_call is the assembly host-call trampoline;
        // cpu.sp is the guest argument stack, as in C.
        let r = unsafe {
            tl_host_call(
                fn_ptr,
                recv as i64,
                hsel as i64,
                cpu.x[2] as i64,
                cpu.x[3] as i64,
                cpu.x[4] as i64,
                cpu.x[5] as i64,
                cpu.sp as *mut u64,
                8,
            )
        };
        cpu.x[0] = r as u64;
        cpu.pc = strip_pac(cpu.x[30]);
        return true;
    }

    // SAFETY: method_getTypeEncoding from the loaded runtime.
    let enc_host = unsafe { (rt.get_type_encoding)(meth) };
    if enc_host.is_null() {
        return false;
    }
    // C copies into enc[1024] with snprintf (silent truncation).
    let enc_full = unsafe { CStr::from_ptr(enc_host) }.to_bytes();
    let enc: Vec<u8> = enc_full[..enc_full.len().min(1023)].to_vec();

    let p0 = objc_skip_quals(&enc, 0);
    let rend = objc_type_end(&enc, p0);
    // Return-type copy capped at 255 bytes (retcopy[256] in C).
    let ret_end = rend.min(p0 + 255);
    let retcopy: Vec<u8> = enc[p0..ret_end].to_vec();

    let size_of = |suffix: &[u8]| -> usize {
        // SAFETY: rt.size_and_alignment came from dlsym (readiness).
        unsafe { nsget_size(suffix, rt.size_and_alignment) }
    };
    let rti0 = objc_classify_with(&retcopy, 0, &size_of);
    let use_sret = sysv_use_sret(&rti0, is_stret);
    let args_pos = skip_self_cmd(&enc, rend);

    let mut sret_tmp = [0u8; 512];
    let mut m = marshal_host_args(
        cpu,
        &enc,
        args_pos,
        recv,
        hsel as usize as u64,
        use_sret,
        sret_tmp.as_mut_ptr() as usize as u64,
        &size_of,
        hooks.rd_mem,
        hooks.trace_imports,
    );

    if hooks.trace_imports {
        let halves = |v: u128| -> (f64, f64) {
            let b = v.to_le_bytes();
            (
                f64::from_bits(get_u64_le(&b, 0)),
                f64::from_bits(get_u64_le(&b, 8)),
            )
        };
        let (d0, d1) = halves(m.fp[0]);
        let (e0, e1) = halves(m.fp[1]);
        eprintln!(
            "tl-run: msgSend {} recv={:#x} nfp={} nsb={} gp={:#x} {:#x} {:#x} {:#x} {:#x} {:#x} fp0={},{} fp1={},{}",
            sel_cs.to_string_lossy(),
            recv,
            m.fp_dst,
            m.nsb,
            m.gp[0],
            m.gp[1],
            m.gp[2],
            m.gp[3],
            m.gp[4],
            m.gp[5],
            d0,
            d1,
            e0,
            e1
        );
    }

    apply_guest_proxies(&mut m, hooks.guest_obj_like, hooks.proxy_for);

    let mut fpout: u128 = 0;
    let call_fn = if use_sret && !rt.objc_msg_send_stret.is_null() {
        rt.objc_msg_send_stret
    } else {
        fn_ptr
    };
    // SAFETY: tl_host_call_fp assembly trampoline; m.fp/m.stackbytes
    // live across the call, as do the guest registers they came from.
    let r = unsafe {
        tl_host_call_fp(
            call_fn,
            m.gp[0] as i64,
            m.gp[1] as i64,
            m.gp[2] as i64,
            m.gp[3] as i64,
            m.gp[4] as i64,
            m.gp[5] as i64,
            m.fp.as_mut_ptr(),
            m.fp_dst as i64,
            m.stackbytes.as_mut_ptr().cast::<u64>(),
            ((m.nsb + 7) / 8) as i64,
            &mut fpout,
        )
    };

    if use_sret {
        if hooks.trace_imports {
            let mut dv = [0f64; 4];
            for k in 0..4 {
                dv[k] = f64::from_bits(get_u64_le(&sret_tmp, k * 8));
            }
            eprintln!(
                "tl-run: sret({}) tmp={} {} {} {} callfn={:p} r={:#x}",
                sel_cs.to_string_lossy(),
                dv[0],
                dv[1],
                dv[2],
                dv[3],
                call_fn,
                r
            );
        }
        distribute_sret_return(cpu, &rti0, &sret_tmp);
    } else {
        distribute_register_return(cpu, r, fpout, &retcopy, &size_of);
    }
    cpu.pc = strip_pac(cpu.x[30]);
    true
}

/// `try_msgsend` host path against this thread's mirrored `CPU`
/// (the C global `cpu`).
pub fn try_msgsend_host_current(
    name: &[u8],
    fn_ptr: *mut c_void,
    guest_host_meth: *mut c_void,
    hooks: &MsgSendHostHooks,
) -> bool {
    CPU.with(|c| {
        let mut cpu = c.borrow_mut();
        try_msgsend_host(&mut cpu, name, fn_ptr, guest_host_meth, hooks)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Stubs so the test binary links without the C objects (dropped at
    // integration; see header TODOs).
    #[no_mangle]
    pub extern "C" fn rd_mem(_addr: u64, _size: c_int) -> u64 {
        0
    }
    #[no_mangle]
    pub extern "C" fn strip_pac_impl(a: u64) -> u64 {
        a
    }
    #[no_mangle]
    pub extern "C" fn tl_host_call(
        _fn_ptr: *mut c_void,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _a3: i64,
        _a4: i64,
        _a5: i64,
        _stack_args: *mut u64,
        _n_stack: i64,
    ) -> i64 {
        0
    }
    #[no_mangle]
    pub extern "C" fn tl_host_call_fp(
        _fn_ptr: *mut c_void,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _a3: i64,
        _a4: i64,
        _a5: i64,
        _fp_bits: *mut u128,
        _nfp: i64,
        _stack_args: *mut u64,
        _n_stack: i64,
        fp_out: *mut u128,
    ) -> i64 {
        if !fp_out.is_null() {
            // SAFETY: caller passes a valid u128 slot.
            unsafe { *fp_out = 0 };
        }
        0
    }

    /// Stand-in for NSGetSizeAndAlignment over the test encodings.
    fn fake_size(suffix: &[u8]) -> usize {
        const TABLE: &[(&[u8], usize)] = &[
            (b"{CGRect", 32),
            (b"{CGPoint=dd}", 16),
            (b"{P=dd}", 16),
            (b"{F=ffff}", 16),
            (b"{Mixed=di}", 16),
            (b"{Pair=qq}", 16),
            (b"{Big=qqqq}", 32),
            (b"{One=q}", 8),
        ];
        for &(pfx, sz) in TABLE {
            if suffix.starts_with(pfx) {
                return sz;
            }
        }
        match suffix.first().copied().unwrap_or(0) {
            b'f' => 4,
            b'd' | b'q' | b'@' | b'^' | b'*' => 8,
            b'i' => 4,
            _ => 0,
        }
    }

    fn classify(enc: &[u8]) -> ObjCType {
        objc_classify_with(enc, 0, &fake_size)
    }

    #[test]
    fn type_end_and_quals() {
        assert_eq!(objc_skip_quals(b"rnNoORVq", 0), 7);
        assert_eq!(objc_type_end(b"{CGPoint=dd}q", 0), 12);
        assert_eq!(objc_type_end(b"[4d]q", 0), 4);
        assert_eq!(objc_type_end(b"^dd", 0), 2); // ^ recurses into one pointee type
        assert_eq!(objc_type_end(b"\"name\"i", 0), 6);
        assert_eq!(objc_type_end(b"r{CGRect={CGPoint=dd}{CGPoint=dd}}", 0), 34);
    }

    #[test]
    fn classify_hfa_doubles_and_floats() {
        let t = classify(b"{CGPoint=dd}");
        assert!(t.is_struct && t.is_fp_hfa && t.scalar_fp == false);
        assert_eq!(t.fp_leaves, 2);
        assert!(t.all_double && !t.all_float);
        assert_eq!(t.size, 16);

        let t = classify(b"{F=ffff}");
        assert!(t.is_fp_hfa && t.all_float && !t.all_double);
        assert_eq!(t.fp_leaves, 4);

        let t = classify(b"{CGRect={CGPoint=dd}{CGPoint=dd}}");
        assert!(t.is_fp_hfa && t.all_double);
        assert_eq!(t.fp_leaves, 4);
        assert_eq!(t.size, 32);
    }

    #[test]
    fn classify_mixed_gp_and_missing_eq() {
        let t = classify(b"{Mixed=di}");
        assert!(t.is_struct && !t.is_fp_hfa);
        assert_eq!(t.fp_leaves, 1);
        assert!(!t.all_double && !t.all_float);

        let t = classify(b"{Pair=qq}");
        assert!(!t.is_fp_hfa && t.fp_leaves == 0 && t.size == 16);

        // No '=': non-HFA, both all_* still set (C memset + =1).
        let t = classify(b"{Foo}");
        assert!(t.is_struct && !t.is_fp_hfa && t.fp_leaves == 0);
        assert!(t.all_double && t.all_float);
    }

    #[test]
    fn classify_scalars() {
        let f = classify(b"f");
        assert!(f.scalar_fp && !f.all_double && f.all_float);
        let d = classify(b"d");
        assert!(d.scalar_fp && d.all_double && !d.all_float);
        let q = classify(b"q");
        assert!(!q.scalar_fp && q.all_double && q.all_float);
    }

    #[test]
    fn sysv_use_sret_rules() {
        assert!(sysv_use_sret(&classify(b"{Big=qqqq}"), false)); // >16
        assert!(sysv_use_sret(&classify(b"{Mixed=di}"), false)); // mixed
        assert!(sysv_use_sret(&classify(b"{Pair=qq}"), false)); // GP pair >8
        assert!(!sysv_use_sret(&classify(b"{One=q}"), false));
        assert!(!sysv_use_sret(&classify(b"{CGPoint=dd}"), false)); // HFA reg
        assert!(sysv_use_sret(&classify(b"{CGPoint=dd}"), true)); // _stret name
    }

    fn no_rd(_addr: u64, _size: c_int) -> u64 {
        0
    }

    #[test]
    fn marshal_hfa_le16_one_eightbyte_per_xmm_plus_stack_mirror() {
        let mut cpu = Cpu::new();
        cpu.v[0][0] = 1.5f64.to_bits();
        cpu.v[1][0] = 2.5f64.to_bits();
        cpu.x[2] = 0xAA;
        let m = marshal_host_args(
            &cpu,
            b"{CGPoint=dd}q",
            0,
            0x1111,
            0x2222,
            false,
            0,
            &fake_size,
            &no_rd,
            false,
        );
        assert_eq!(m.gp[0], 0x1111);
        assert_eq!(m.gp[1], 0x2222);
        assert_eq!(m.gp[2], 0xAA);
        // Two eightbytes -> two xmm registers (not packed into one).
        assert_eq!(m.fp_dst, 2);
        assert_eq!(m.fp[0] as u64, 1.5f64.to_bits());
        assert_eq!(m.fp[1] as u64, 2.5f64.to_bits());
        // Full struct mirrored to stack bytes.
        assert_eq!(m.nsb, 16);
        assert_eq!(get_u64_le(&m.stackbytes, 0), 1.5f64.to_bits());
        assert_eq!(get_u64_le(&m.stackbytes, 8), 2.5f64.to_bits());
    }

    #[test]
    fn marshal_hfa_gt16_packed_xmm_plus_stack_copy() {
        let mut cpu = Cpu::new();
        cpu.v[0][0] = 1.0f64.to_bits();
        cpu.v[1][0] = 2.0f64.to_bits();
        cpu.v[2][0] = 3.0f64.to_bits();
        cpu.v[3][0] = 4.0f64.to_bits();
        let m = marshal_host_args(
            &cpu,
            b"{CGRect={CGPoint=dd}{CGPoint=dd}}",
            0,
            1,
            2,
            false,
            0,
            &fake_size,
            &no_rd,
            false,
        );
        assert_eq!(m.fp_dst, 2);
        let b0 = m.fp[0].to_le_bytes();
        assert_eq!(get_u64_le(&b0, 0), 1.0f64.to_bits());
        assert_eq!(get_u64_le(&b0, 8), 2.0f64.to_bits());
        let b1 = m.fp[1].to_le_bytes();
        assert_eq!(get_u64_le(&b1, 0), 3.0f64.to_bits());
        assert_eq!(get_u64_le(&b1, 8), 4.0f64.to_bits());
        assert_eq!(m.nsb, 32);
        assert_eq!(get_u64_le(&m.stackbytes, 24), 4.0f64.to_bits());
    }

    #[test]
    fn marshal_gp_struct_and_large_struct_by_ref() {
        let mut cpu = Cpu::new();
        cpu.x[2] = 0xA0;
        cpu.x[3] = 0xA1;
        cpu.x[4] = 0xA2;
        let m = marshal_host_args(
            &cpu,
            b"{Pair=qq}{Big=qqqq}",
            0,
            1,
            2,
            false,
            0,
            &fake_size,
            &no_rd,
            false,
        );
        // GP pair takes two slots; big struct pointer passes through.
        assert_eq!(m.gp[2], 0xA0);
        assert_eq!(m.gp[3], 0xA1);
        assert_eq!(m.gp[4], 0xA2);
    }

    #[test]
    fn marshal_varargs_tail_gp_then_fp_no_fp_stack() {
        let mut cpu = Cpu::new();
        cpu.v[0][0] = 3.0f64.to_bits();
        for i in 0..6 {
            cpu.x[2 + i] = 0xB0 + i as u64;
        }
        let m = marshal_host_args(
            &cpu,
            b"d.",
            0,
            1,
            2,
            false,
            0,
            &fake_size,
            &no_rd,
            false,
        );
        assert_eq!(m.fp[0] as u64, 3.0f64.to_bits());
        assert_eq!(m.gp[2], 0xB0);
        assert_eq!(m.gp[5], 0xB3);
        // x6/x7 overflow to stack words.
        assert_eq!(m.nsb, 16);
        assert_eq!(get_u64_le(&m.stackbytes, 0), 0xB4);
        assert_eq!(get_u64_le(&m.stackbytes, 8), 0xB5);
        // Remaining v lanes fill fp regs (all zero here).
        assert_eq!(m.fp_dst, 8);
    }

    #[test]
    fn marshal_sret_pointer_is_gp0() {
        let cpu = Cpu::new();
        let m = marshal_host_args(
            &cpu, b"q", 0, 0x1111, 0x2222, true, 0x5151, &fake_size, &no_rd, false,
        );
        assert_eq!(m.gp[0], 0x5151);
        assert_eq!(m.gp[1], 0x1111);
        assert_eq!(m.gp[2], 0x2222);
        assert_eq!(m.gp[3], 0); // guest x[2]
    }

    #[test]
    fn sret_return_distribution() {
        // HFA -> v regs, x0 = 0.
        let mut cpu = Cpu::new();
        let mut tmp = [0u8; 512];
        tmp[0..8].copy_from_slice(&1.25f64.to_bits().to_le_bytes());
        tmp[8..16].copy_from_slice(&2.25f64.to_bits().to_le_bytes());
        let rti = classify(b"{CGPoint=dd}");
        cpu.x[0] = 99;
        distribute_sret_return(&mut cpu, &rti, &tmp);
        assert_eq!(cpu.v[0][0], 1.25f64.to_bits());
        assert_eq!(cpu.v[1][0], 2.25f64.to_bits());
        assert_eq!(cpu.v[0][1], 0);
        assert_eq!(cpu.x[0], 0);

        // GP pair -> x0/x1.
        let mut cpu = Cpu::new();
        tmp[0..8].copy_from_slice(&0x1111u64.to_le_bytes());
        tmp[8..16].copy_from_slice(&0x2222u64.to_le_bytes());
        let rti = classify(b"{Pair=qq}");
        distribute_sret_return(&mut cpu, &rti, &tmp);
        assert_eq!(cpu.x[0], 0x1111);
        assert_eq!(cpu.x[1], 0x2222);

        // >16 non-HFA -> x8 buffer, x0 = x8.
        let mut cpu = Cpu::new();
        let mut buf = [0u8; 64];
        cpu.x[8] = buf.as_mut_ptr() as u64;
        let rti = classify(b"{Big=qqqq}");
        tmp[0] = 0x5A;
        distribute_sret_return(&mut cpu, &rti, &tmp);
        assert_eq!(cpu.x[0], cpu.x[8]);
        assert_eq!(buf[0], 0x5A);
    }

    #[test]
    fn register_return_distribution() {
        // float scalar via fpout low32.
        let mut cpu = Cpu::new();
        cpu.v[0][1] = 77;
        distribute_register_return(&mut cpu, 5, 1.5f64.to_bits() as u128, b"f", &fake_size);
        assert_eq!(cpu.x[0], 5);
        assert_eq!(cpu.v[0][0], 1.5f64.to_bits() as u32 as u64);
        assert_eq!(cpu.v[0][1], 0);

        // double scalar via fpout low64.
        let mut cpu = Cpu::new();
        cpu.v[0][1] = 77;
        distribute_register_return(&mut cpu, 6, 2.5f64.to_bits() as u128, b"d", &fake_size);
        assert_eq!(cpu.v[0][0], 2.5f64.to_bits());
        assert_eq!(cpu.v[0][1], 0);

        // HFA <=16: fpout's 16 bytes into v0.
        let mut cpu = Cpu::new();
        let mut packed = [0u8; 16];
        packed[0..8].copy_from_slice(&1.0f64.to_bits().to_le_bytes());
        packed[8..16].copy_from_slice(&2.0f64.to_bits().to_le_bytes());
        distribute_register_return(
            &mut cpu,
            7,
            u128::from_le_bytes(packed),
            b"{CGPoint=dd}",
            &fake_size,
        );
        assert_eq!(cpu.v[0][0], 1.0f64.to_bits());
        assert_eq!(cpu.v[0][1], 2.0f64.to_bits());
    }

    #[test]
    fn proxy_substitution_gp_and_stack() {
        let mut m = MarshaledArgs::new();
        m.gp = [9, 9, 0x1000, 0x2000, 0x3000, 0x4000];
        m.stackbytes[0..8].copy_from_slice(&0x2000u64.to_le_bytes());
        m.nsb = 8;
        apply_guest_proxies(
            &mut m,
            &|v: u64| v == 0x2000 || v == 0x3000,
            &|v: u64| v + 0x100000,
        );
        assert_eq!(m.gp[2], 0x1000); // not obj-like: untouched
        assert_eq!(m.gp[3], 0x102000);
        assert_eq!(m.gp[4], 0x103000);
        assert_eq!(get_u64_le(&m.stackbytes, 0), 0x102000);
    }
}
