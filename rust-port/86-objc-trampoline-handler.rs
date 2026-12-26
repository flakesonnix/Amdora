//! Slice 86 — ObjC IMP trampoline handler (`tl_trampoline_handler`):
//! SysV (host) -> AAPCS (guest ARM64) argument/return marshaling for
//! guest methods installed as native IMPs on host mirror classes.
//!
//! C sources ported:
//! - `src/hostcall.c:991-1121` — `tl_trampoline_handler`: the two-
//!   interpretation `_cmd` resolution (plain vs SysV-sret entry),
//!   signature-driven SysV->AAPCS argument translation, `guest_sret`
//!   x8 setup, the guest IMP call, and return placement back into
//!   `TlImpCtx` (`rax`/`rdx`/`xmm0` slots, or the SysV sret buffer).
//! - `src/hostcall.c:972-984` — `tl_try_trampoline_interp`: resolves
//!   `(self, _cmd)` to a guest IMP via the canonical selector name.
//! - `src/hostcall.c:985-990` — `tl_ret_is_sysv_sret`: SysV MEMORY-
//!   class return test on the method type encoding.
//! - `src/hostcall.c:902` — `TlImpCtx` (`gp[6]`, `fp[8]`, `stack_args`,
//!   `al`), as produced by the asm gate:
//! - `src/host_call.s:108-142` — `tl_imp_trampoline`: saves
//!   `rdi rsi rdx rcx r8 r9` at 0..48, `xmm0..7` at 48..176, the
//!   caller stack-args pointer (`rbp+16`) at 176 and `rax` (`al`) at
//!   184, calls the handler, then reloads `rax`/`rdx`/`xmm0` from
//!   offsets 0/8/48. Layout is 192 bytes, 16-byte aligned (asserted).
//! - Context only: `src/hostcall.c:636` registers `tl_imp_trampoline`
//!   as the IMP for every guest method on a mirror class.
//!
//! Supporting pieces ported locally because the three functions above
//! call them directly (deduplicate at integration, see TODOs):
//! - `src/hostcall.c:956-966` — `tl_trampoline_resolve_self`.
//! - `src/hostcall.c:967-971` — `tl_selname_ok`.
//! - `src/hostcall.c:314-323` — `objc_skip_quals`, `objc_skip_digits`,
//!   `objc_type_end` (as index-based helpers over a byte slice).
//! - `src/hostcall.c:324-349` — `ObjCType`, `objc_classify`.
//! - `src/hostcall.c:408` — `GuestMethodInfo`.
//! - `src/tl.h:61` — `Cpu` layout, mirrored as a thread-local only so
//!   the return registers can be read after the guest call (TODO 1).
//!
//! Referenced but NOT ported here (declared `extern "C"` below):
//! - `guest_lookup_method2` (`hostcall.c:438-458`),
//!   `guest_call_imp_regs` (`hostcall.c:465-501`),
//!   `tl_guest_klass_of_class` (`hostcall.c:553-556`),
//!   `tl_proxy_guest_obj` (`hostcall.c:769-772`), `rd_mem` (`tl.h:54`),
//!   libc `calloc`/`free`, and the `p_sel_getName_fn` /
//!   `p_object_getClass_fn` / `p_sizealign_fn` globals populated by
//!   `objc_rt_init` (`hostcall.c:287-313`).
//!
//! Semantics preserved (including C quirks; do not "fix" silently):
//! - Two-interpretation `_cmd` resolution, in C order: interpretation
//!   A treats `gp[0]`/`gp[1]` as `self`/`_cmd` and is accepted only
//!   when the found method's return is NOT a SysV sret; failing that,
//!   interpretation B treats `gp[0]`/`gp[1]`/`gp[2]` as
//!   `sret`/`self`/`_cmd` and is accepted only when the return IS a
//!   SysV sret (`size > 16`, or a non-HFA struct with FP leaves).
//!   Neither found: `gp[0] = gp[1] = fp[0] = 0`, everything else in
//!   the context untouched, after the `TL_TRACE_DL` line.
//! - Argument translation walks the `self`/`_cmd`-skipped type list
//!   with three independent source cursors: SysV GP regs `ctx.gp`
//!   (index 2, or 3 under B, spilling to `ctx.stack_args` past the
//!   six GP slots), SysV xmm regs `ctx.fp` (`fp_src`), and the
//!   SysV stack slots (`stk_src`).
//!   - FP-HFA struct arg with `fp_leaves <= 4`: the SysV source bytes
//!     are gathered into a 512-byte `srcb` — for `size <= 32`, one
//!     packed 16-byte xmm per `(size+15)/16` slots; for `size > 32`,
//!     the first two xmm (32 bytes) followed by the remainder copied
//!     from `stack_args` (`ceil(rem/8)` slots consumed). Then the
//!     guest side takes one SIMD reg *per leaf* (AAPCS-unpacked:
//!     `float` leaves as u32, `double` leaves as u64, zero-extended)
//!     when `fpidx + fp_leaves <= 8`, else the whole struct copy goes
//!     to the guest stack (8-aligned length). If `fp_src` is already
//!     exhausted, the xmm chunk is left zero in `srcb` (C keeps
//!     looping over slots and merely skips the copy).
//!   - Scalar FP arg: low 64 bits of the next `ctx.fp` xmm (0 when
//!     exhausted) into the next guest FP reg, else the guest stack.
//!   - GP struct arg with `size <= 16`: one guest GP slot per
//!     `ceil(size/8)` eightbytes read from the GP/stack source.
//!   - Everything else (GP scalars and large/by-reference structs):
//!     a single GP slot passed through unchanged — both ABIs hand
//!     over a value or a pointer in one GP register. Guest GP slots
//!     past x7 spill to the guest stack in order.
//!   - `'.'` (variadic marker in the encoding): stops the typed walk
//!     and drains the leftovers — remaining SysV GP regs into guest
//!     GP regs, remaining SysV xmm into guest FP regs, then stack
//!     slots copied onto the guest stack while `gpidx < 8` and
//!     `stk_src < 64` and space remains. C quirk preserved: that
//!     third loop never advances `gpidx`, so it runs until the
//!     512-byte stack buffer fills or 64 source slots are consumed.
//!   - Any destination overflow (guest stack buffer full) silently
//!     drops the argument, exactly as C's bounded copies do.
//! - `guest_sret` (struct, non-HFA, `size > 16`) needs an x8 buffer:
//!   under interpretation B with a non-null SysV sret pointer the
//!   guest writes straight into the caller's buffer (`x8 = sretptr`);
//!   otherwise a zeroed 512-byte `calloc` buffer is passed as x8 and
//!   `free`d after the call, as in C (including the unchecked
//!   null-`calloc` case, which leaves `x8 = 0`).
//! - Return placement, three ways, in C order:
//!   1. SysV sret entry (`sysv_sret` and `sretptr != 0`): fill the
//!      caller's sret buffer — HFA returns are re-packed from
//!      `cpu.v[li][0]` (floats 4 B/leaf, doubles 8 B/leaf, first 4
//!      leaves, capped at 64 bytes), `size <= 16` structs come from
//!      `cpu.x[0]`/`cpu.x[1]`; larger non-HFA and scalar returns
//!      write nothing. Then `gp[0] = sretptr`, `gp[1] = fp[0] = 0`.
//!   2. `guest_sret` with a heap `sretbuf` (caller used plain
//!      msgSend, i.e. no SysV sret slot): register return is
//!      impossible; `gp[0] = x8`, `gp[1] = fp[0] = 0`.
//!   3. Otherwise `gp[0] = cpu.x[0]`, `gp[1] = cpu.x[1]`, and `fp[0]`
//!      is the HFA-packed `xmm0` (floats: first 4 leaves packed into
//!      16 bytes; doubles: first 2 leaves into the low 16 bytes) or,
//!      for non-HFA returns, the full 128-bit `cpu.v[0]`.
//!   C quirk preserved: `guest_call_imp_regs` propagates only
//!   `v0`/`v1` (besides `x0`/`x1`) back into the outer `cpu`
//!   (`hostcall.c:491-497`), so HFA return packing for leaves 2-3
//!   reads the *pre-call* `cpu.v[2..4][0]` values in C. The snapshot
//!   below reads all four lanes from the mirrored `CPU`, which
//!   reproduces that behaviour once the storage is unified (TODO 1).
//! - `ctx.al` is saved by the asm but never read by the handler
//!   (the FP source cursor is driven by the type walk / `'.'`), and
//!   `is_class`/`klass` from resolution are not used past lookup.
//! - Type-string parsing quirks kept: `objc_classify` searches for
//!   `'='` over the whole remainder of the string (not just inside
//!   the struct), `objc_type_end` tracks only the matched bracket
//!   character for `{}`/`[]`, and `all_double`/`all_float` start at
//!   1 and are cleared per leaf kind exactly as in C.
//! - Byte copies that C does with `memcpy` on a little-endian host
//!   are spelled as explicit little-endian loads/stores here (the
//!   SysV host is x86_64; guest stack/FP bytes are LE by ABI too).
//!
//! Rust-shape deviations (observable behaviour unchanged):
//! - `tl_try_trampoline_interp` returns `Option<TrampolineInterp>`
//!   instead of C out-params; `tl_trampoline_resolve_self` returns a
//!   `(guest, klass, is_class)` tuple. C writes the outs only on
//!   success/all paths respectively, which this preserves.
//! - Type encodings are `&[u8]` slices (usually
//!   `GuestMethodInfo::types_bytes`) with index cursors instead of
//!   `const char *` walking; `objc_classify` returns `ObjCType`.
//! - Trace lines go through `eprintln!` with `TL_TRACE_DL` re-tested
//!   (`var_os().is_some()`, so an empty value still counts, as with
//!   C `getenv`) at each original site; buffering may differ.
//!
//! Integration TODOs:
//! 1. CPU storage: define `Cpu`/`CPU` once (slices 01/54/63 already
//!    mirror it) and unify with C's `_Thread_local Cpu cpu`
//!    (`tl.h:62`, defined in interp.c), so the `guest_call_imp_regs`
//!    that actually runs deposits `x0`/`x1`/`v0`/`v1` where
//!    `guest_ret_regs` reads them. Until then the extern C call
//!    updates C's `cpu`, not this mirror.
//! 2. De-static or port the externs: `guest_lookup_method2`,
//!    `guest_call_imp_regs`, `tl_guest_klass_of_class`,
//!    `tl_proxy_guest_obj` and the `p_*_fn` globals are `static` in
//!    `hostcall.c` today, so linking needs them exported (drop
//!    `static`) or replaced by their Rust slices; `objc_rt_init`
//!    (`hostcall.c:287-313`) must populate the `p_*_fn` globals, and
//!    `objc_classify` panics if `p_sizealign_fn` is still null
//!    (C would call through null; the trampoline is only installed
//!    after a successful `objc_rt_init`, which requires it).
//! 3. Deduplicate `ObjCType`/`objc_classify`/skip helpers and
//!    `GuestMethodInfo` with whichever hostcall slice owns the
//!    ObjC runtime bridging (`hostcall.c:232-349,408`); this slice
//!    keeps local copies so it stands alone.
//! 4. `TlImpCtx` here is the *actual* 192-byte asm layout
//!    (`host_call.s:108-142`), not the proposed 304-byte layout in
//!    `agents-next/34-imp-trampolines.md` §5.1. Keep the offset/size
//!    asserts in sync with the asm if it ever changes.
//! 5. Precondition (as in C): `ctx.stack_args` points at readable
//!    SysV stack argument slots. Source-slot consumption is driven
//!    by the type string and is unbounded on the GP path, so a
//!    malformed encoding reads past the caller's stack area — same
//!    exposure as C; hardening belongs to a separate slice.
//! 6. `tl_trampoline_handler` is the C-ABI entry the asm calls; it
//!    adds no null check on `ctx` (C dereferences it directly).

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr};
use std::ptr;

// ---------------------------------------------------------------------------
// Function-pointer types for the ObjC runtime globals (hostcall.c:233-264)
// ---------------------------------------------------------------------------

/// `tl_selname_fn`: `const char *(*)(void*)` — `sel_getName`.
pub type TlSelNameFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
/// `tl_objclass_fn`: `void *(*)(void*)` — `object_getClass`.
pub type TlObjClassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
/// `tl_sizealign_fn`:
/// `const char *(*)(const char*, unsigned long*, unsigned long*)` —
/// `NSGetSizeAndAlignment` (the alignment out-param is always null here).
pub type TlSizeAlignFn =
    unsafe extern "C" fn(*const c_char, *mut c_ulong, *mut c_ulong) -> *const c_char;

extern "C" {
    // Runtime function pointers, populated by `objc_rt_init`
    // (hostcall.c:287-313); `static` in C today — see TODO 2.
    pub static mut p_sel_getName_fn: Option<TlSelNameFn>;
    pub static mut p_object_getClass_fn: Option<TlObjClassFn>;
    pub static mut p_sizealign_fn: Option<TlSizeAlignFn>;

    /// `hostcall.c:438` — guest method lookup over the class chain
    /// plus categories; writes `*out` and returns 1 on a hit.
    pub fn guest_lookup_method2(
        start_node: u64,
        kc_class: u64,
        class_method: c_int,
        selname: *const c_char,
        out: *mut GuestMethodInfo,
        host_super_out: *mut u64,
    ) -> c_int;
    /// `hostcall.c:465` — nested guest IMP call on the IMP stack;
    /// leaves the guest `x0`/`x1`/`v0`/`v1` in the global `cpu`.
    pub fn guest_call_imp_regs(
        imp: u64,
        recv: u64,
        gp: *const u64,
        fp: *const u128,
        stackbytes: *const u8,
        stacksz: c_int,
        x8: u64,
    ) -> c_int;
    /// `hostcall.c:553` — mirror class pointer -> guest class, else 0.
    pub fn tl_guest_klass_of_class(cls: *mut c_void) -> u64;
    /// `hostcall.c:769` — proxy receiver -> guest object it wraps.
    pub fn tl_proxy_guest_obj(this: *mut c_void) -> u64;
    /// `tl.h:54` — guest/host memory read (8 bytes at the call sites here).
    pub fn rd_mem(addr: u64, size: c_int) -> u64;
    /// libc allocation, as used for the `guest_sret` x8 buffer.
    pub fn calloc(count: usize, size: usize) -> *mut c_void;
    pub fn free(ptr: *mut c_void);
}

// ---------------------------------------------------------------------------
// Shared types, defined locally for this slice (see TODOs 1 and 3)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61` (`v_flag` is C's `V`; `v` is `v[32][2]`).
/// Only `x[0]`, `x[1]` and `v[0..4][0]` / `v[0][1]` are read here, as
/// the return-placement code in C reads them.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool,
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
            v_flag: false,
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

/// Register results read back after `guest_call_imp_regs`, mirroring
/// what C finds in the global `cpu`: `x0`/`x1`, the low lanes
/// `v[0..4][0]`, and `v[0][1]` for the full-`v0` return path.
#[derive(Clone, Copy, Debug, Default)]
pub struct GuestRetRegs {
    pub x0: u64,
    pub x1: u64,
    pub v_lo: [u64; 4],
    pub v0_hi: u64,
}

fn guest_ret_regs() -> GuestRetRegs {
    CPU.with(|cpu| {
        let cpu = cpu.borrow();
        GuestRetRegs {
            x0: cpu.x[0],
            x1: cpu.x[1],
            v_lo: [cpu.v[0][0], cpu.v[1][0], cpu.v[2][0], cpu.v[3][0]],
            v0_hi: cpu.v[0][1],
        }
    })
}

/// `hostcall.c:408` — a resolved guest method: IMP address plus its
/// ObjC type encoding (`char types[256]`, NUL-terminated).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GuestMethodInfo {
    pub imp: u64,
    pub types: [u8; 256],
}
impl Default for GuestMethodInfo {
    fn default() -> Self { Self { imp: 0, types: [0; 256] } }
}

impl GuestMethodInfo {
    /// The encoding as a byte slice up to (not including) the first
    /// NUL, matching every C walk that stops at `'\0'` in `types`.
    pub fn types_bytes(&self) -> &[u8] {
        let end = self
            .types
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.types.len());
        &self.types[..end]
    }
}

/// `hostcall.c:324` — classification of one ObjC type. Field types are
/// `bool`/`i32`/`usize` for C's `int`/`unsigned long` flags/count/size.
#[derive(Clone, Copy, Debug)]
pub struct ObjCType {
    pub is_struct: bool,
    pub is_fp_hfa: bool,
    pub scalar_fp: bool,
    pub fp_leaves: i32,
    pub all_double: bool,
    pub all_float: bool,
    pub size: usize,
}

// ---------------------------------------------------------------------------
// TlImpCtx — the asm-produced argument block (hostcall.c:902,
// host_call.s:108-142)
// ---------------------------------------------------------------------------

/// `hostcall.c:902` `typedef struct { uint64_t gp[6];
/// unsigned __int128 fp[8]; uint64_t *stack_args; uint64_t al; }`.
///
/// Produced by `_tl_imp_trampoline` (`host_call.s:114-136`): six SysV
/// GP argument registers at 0, eight full xmm registers at 48,
/// `&stack_args[0]` (just above the return address) at 176, and the
/// entry `rax` count at 184. On return the asm reloads
/// `rax = gp[0]`, `rdx = gp[1]`, `xmm0 = fp[0]`.
///
/// `#[repr(C)]` with `u128` (16-byte alignment, matching
/// `unsigned __int128`) reproduces those offsets exactly; the
/// asserts below pin them.
#[repr(C)]
#[derive(Debug)]
pub struct TlImpCtx {
    /// SysV `rdi rsi rdx rcx r8 r9` (`self`, `_cmd`, then arguments;
    /// shifted by one slot when a SysV sret pointer leads).
    pub gp: [u64; 6],
    /// SysV `xmm0..7`, full 128 bits each.
    pub fp: [u128; 8],
    /// Pointer to the caller's SysV stack arguments.
    pub stack_args: *mut u64,
    /// Entry `rax` (vector-register count); saved by the asm, not
    /// read by the handler.
    pub al: u64,
}

const _: () = assert!(std::mem::align_of::<TlImpCtx>() == 16);
const _: () = assert!(std::mem::size_of::<TlImpCtx>() == 192);
const _: () = assert!(std::mem::offset_of!(TlImpCtx, gp) == 0);
const _: () = assert!(std::mem::offset_of!(TlImpCtx, fp) == 48);
const _: () = assert!(std::mem::offset_of!(TlImpCtx, stack_args) == 176);
const _: () = assert!(std::mem::offset_of!(TlImpCtx, al) == 184);

// ---------------------------------------------------------------------------
// Constants from the handler (hostcall.c:991-1121)
// ---------------------------------------------------------------------------

/// SysV GP argument registers saved in the context (`rdi..r9`).
pub const CTX_GP_COUNT: usize = 6;
/// Guest (AAPCS) GP argument registers the handler fills (`x0..x7`).
pub const GUEST_GP_COUNT: usize = 8;
/// Guest (AAPCS) FP argument registers the handler fills (`v0..v7`).
pub const GUEST_FP_COUNT: usize = 8;
/// Fixed-size guest stack staging buffer (`stackbytes[512]`).
pub const GUEST_STACK_CAP: usize = 512;
/// `sretbuf = calloc(1, 512)` size for a heap `guest_sret` buffer.
pub const SRET_BUF_SIZE: usize = 512;
/// `packed[64]` staging for the SysV-sret HFA return fill.
pub const SRET_HFA_PACK_CAP: usize = 64;
/// Source stack slots drained by the varargs path (`stk_src < 64`).
pub const VARARGS_STACK_SLOTS: usize = 64;
/// `GuestMethodInfo.types` capacity, and the 255-byte `retcopy` cap.
pub const TYPES_CAP: usize = 256;

// ---------------------------------------------------------------------------
// Type-encoding parsing (hostcall.c:314-349), index-based over &[u8]
// ---------------------------------------------------------------------------

fn byte_at(types: &[u8], i: usize) -> u8 {
    if i < types.len() {
        types[i]
    } else {
        0
    }
}

/// `objc_skip_quals` (`hostcall.c:314`): skip `rnNoORV` qualifiers.
pub fn objc_skip_quals(types: &[u8], mut i: usize) -> usize {
    if i > types.len() {
        return types.len();
    }
    while i < types.len() && matches!(types[i], b'r' | b'n' | b'N' | b'o' | b'O' | b'R' | b'V') {
        i += 1;
    }
    i
}

/// `objc_skip_digits` (`hostcall.c:315`): skip frame-offset digits.
pub fn objc_skip_digits(types: &[u8], mut i: usize) -> usize {
    if i > types.len() {
        return types.len();
    }
    while i < types.len() && types[i].is_ascii_digit() {
        i += 1;
    }
    i
}

/// `objc_type_end` (`hostcall.c:316-323`): index just past the type
/// starting at `start` (or `types.len()`, C's pointing-at-NUL, when
/// the encoding runs out). Bracket depth tracks only the matching
/// open/close character, as in C.
pub fn objc_type_end(types: &[u8], start: usize) -> usize {
    let p = objc_skip_quals(types, start);
    if p >= types.len() {
        return p;
    }
    let open = types[p];
    if open == b'{' || open == b'[' {
        let close = if open == b'{' { b'}' } else { b']' };
        let mut depth: i32 = 0;
        let mut i = p;
        while i < types.len() {
            let ch = types[i];
            if ch == open {
                depth += 1;
            } else if ch == close {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            i += 1;
        }
        return types.len();
    }
    if open == b'^' {
        return objc_type_end(types, p + 1);
    }
    if open == b'"' {
        let mut i = p + 1;
        while i < types.len() && types[i] != b'"' {
            i += 1;
        }
        if i < types.len() {
            i += 1;
        }
        return i;
    }
    p + 1
}

/// `objc_classify` (`hostcall.c:325-349`): classify the type at
/// `start`. The size comes from `NSGetSizeAndAlignment` via the
/// `p_sizealign_fn` global, exactly as C; the handle passed to it
/// points into `types`' backing buffer, so `types` must be a slice
/// of a NUL-terminated buffer (`GuestMethodInfo.types` or the
/// handler's `retcopy`) with the terminator at or after `len`.
pub fn objc_classify(types: &[u8], start: usize) -> ObjCType {
    // SAFETY: plain C function-pointer global read; `objc_rt_init`
    // publishes it before any trampoline IMP is registered.
    let f = unsafe { ptr::addr_of!(p_sizealign_fn).read() };
    let f = match f {
        Some(f) => f,
        None => panic!("p_sizealign_fn initialized by objc_rt_init (hostcall.c:311)"),
    };
    classify_with(types, start, f)
}

fn classify_with(types: &[u8], start: usize, sizealign: TlSizeAlignFn) -> ObjCType {
    let mut ti = ObjCType {
        is_struct: false,
        is_fp_hfa: false,
        scalar_fp: false,
        fp_leaves: 0,
        all_double: true,
        all_float: true,
        size: 0,
    };
    let p = objc_skip_quals(types, start);
    let first = byte_at(types, p);
    let mut sz: c_ulong = 0;
    // SAFETY: `types.as_ptr().add(p)` is the C string at `p` in the
    // caller's NUL-terminated buffer (see `objc_classify` contract);
    // `sz` outlives the call and the alignment slot is null as in C.
    unsafe {
        sizealign(types.as_ptr().add(p).cast::<std::ffi::c_char>(), &mut sz, ptr::null_mut());
    }
    ti.size = sz as usize;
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
    // C: `strchr(p, '=')` over the rest of the whole encoding string.
    let eq = types[p..]
        .iter()
        .position(|&b| b == b'=')
        .map(|off| p + off);
    let eq = match eq {
        Some(eq) => eq,
        None => {
            ti.is_fp_hfa = false;
            return ti;
        }
    };
    let mut f = eq + 1;
    while f < types.len() && types[f] != b'}' {
        f = objc_skip_digits(types, objc_skip_quals(types, f));
        if byte_at(types, f) == b'}' {
            break;
        }
        if byte_at(types, f) == b'"' {
            f += 1;
            while f < types.len() && types[f] != b'"' {
                f += 1;
            }
            if f < types.len() {
                f += 1;
            }
            continue;
        }
        if byte_at(types, f) == 0 || byte_at(types, f) == b'}' {
            break;
        }
        let sub = classify_with(types, f, sizealign);
        if sub.is_struct {
            if !sub.is_fp_hfa {
                ti.is_fp_hfa = false;
            }
            ti.fp_leaves += sub.fp_leaves;
            ti.all_double &= sub.all_double;
            ti.all_float &= sub.all_float;
        } else if sub.scalar_fp {
            ti.fp_leaves += 1;
            if byte_at(types, f) == b'f' {
                ti.all_double = false;
            } else {
                ti.all_float = false;
            }
        } else {
            ti.is_fp_hfa = false;
            ti.all_double = false;
            ti.all_float = false;
        }
        f = objc_type_end(types, f);
    }
    if ti.fp_leaves == 0 {
        ti.is_fp_hfa = false;
    }
    ti
}

/// `tl_ret_is_sysv_sret` (`hostcall.c:985-990`): the return type at
/// the head of `types` is a SysV MEMORY-class struct — always for
/// `size > 16`, and for smaller structs that are not pure FP HFAs
/// when they still contain FP leaves (mixed FP+GP eightbytes).
pub fn tl_ret_is_sysv_sret(types: &[u8]) -> bool {
    let rti = objc_classify(types, 0);
    rti.is_struct && (rti.size > 16 || (!rti.is_fp_hfa && rti.fp_leaves > 0))
}

// ---------------------------------------------------------------------------
// Selector resolution (hostcall.c:956-984)
// ---------------------------------------------------------------------------

/// `tl_selname_ok` (`hostcall.c:967-971`): non-null, non-empty, and
/// all-printable within the first 200 bytes (the loop bound is C's;
/// a 200-byte name with no NUL yet is rejected).
pub fn tl_selname_ok(s: *const c_char) -> bool {
    if s.is_null() {
        return false;
    }
    for i in 0..200 {
        // SAFETY: C reads `s[i]` for i in 0..200 in the same bound.
        let c = unsafe { *s.add(i) } as u8;
        if c == 0 {
            return i > 0;
        }
        if c < 32 || c > 126 {
            return false;
        }
    }
    false
}

/// Canonical selector name for a host SEL value, or null when the
/// runtime function pointer is not installed. (C open-codes the
/// `p_sel_getName_fn` check at each site; the outcome is the same.)
fn sel_get_name(cmd: u64) -> *const c_char {
    // SAFETY: plain C function-pointer global read.
    let f = unsafe { ptr::addr_of!(p_sel_getName_fn).read() };
    match f {
        Some(f) => {
            // SAFETY: `cmd` is a host SEL pointer as handed in by the
            // host runtime, exactly as C casts it to `void *`.
            unsafe { f(cmd as *mut c_void) }
        }
        None => ptr::null(),
    }
}

/// What a successful resolution produced (C's out-params).
#[derive(Clone, Copy, Debug)]
pub struct TrampolineInterp {
    pub guest: u64,
    pub klass: u64,
    pub is_class: bool,
    pub mi: GuestMethodInfo,
}

/// `tl_trampoline_resolve_self` (`hostcall.c:956-966`): a mirror
/// class passed as `self` resolves to the guest class itself
/// (`is_class`); a mirror instance resolves to itself with its guest
/// class; anything else is unwrapped through the proxy ivar down to
/// the guest object, whose `isa` word is the guest class.
pub fn tl_trampoline_resolve_self(self_in: u64) -> (u64, u64, bool) {
    // SAFETY: integer-to-pointer casts of the receiver, as in C.
    let this = self_in as *mut c_void;
    let asclass = unsafe { tl_guest_klass_of_class(this) };
    if asclass != 0 {
        return (asclass, asclass, true);
    }
    // SAFETY: plain C function-pointer global read.
    let get_class = unsafe { ptr::addr_of!(p_object_getClass_fn).read() };
    let cls = match get_class {
        Some(f) => {
            // SAFETY: receiver pointer as in C.
            unsafe { f(this) }
        }
        None => ptr::null_mut(),
    };
    let gk = if !cls.is_null() {
        // SAFETY: host class pointer returned just above.
        unsafe { tl_guest_klass_of_class(cls) }
    } else {
        0
    };
    if gk != 0 {
        return (self_in, gk, false);
    }
    let guest = unsafe { tl_proxy_guest_obj(this) };
    let klass = if guest != 0 {
        unsafe { rd_mem(guest, 8) }
    } else {
        0
    };
    (guest, klass, false)
}

/// `tl_try_trampoline_interp` (`hostcall.c:972-984`): resolve
/// `(self_in, cmd)` to a guest method. Returns `None` wherever C
/// returns 0 — null `_cmd`, missing `sel_getName`, an implausible
/// selector name, an unresolvable receiver/class, or no guest IMP.
pub fn tl_try_trampoline_interp(self_in: u64, cmd: u64) -> Option<TrampolineInterp> {
    if cmd == 0 {
        return None;
    }
    // SAFETY: plain C function-pointer global read (C's null check).
    let get_name = unsafe { ptr::addr_of!(p_sel_getName_fn).read() };
    let f = get_name?;
    let selname = unsafe { f(cmd as *mut c_void) };
    if !tl_selname_ok(selname) {
        return None;
    }
    let (guest, klass, is_class) = tl_trampoline_resolve_self(self_in);
    if guest == 0 || klass == 0 {
        return None;
    }
    // SAFETY: `klass` is a live guest class pointer here, as in C.
    let start_node = if is_class {
        unsafe { rd_mem(klass, 8) }
    } else {
        klass
    };
    let mut mi = GuestMethodInfo::default();
    let mut host_super: u64 = 0;
    // SAFETY: `selname` is a valid C string name, `mi`/`host_super`
    // are valid out-pointers; the callee only writes `mi` on a hit.
    let rc = unsafe {
        guest_lookup_method2(
            start_node,
            klass,
            if is_class { 1 } else { 0 },
            selname,
            &mut mi,
            &mut host_super,
        )
    };
    if rc == 0 {
        return None;
    }
    Some(TrampolineInterp {
        guest,
        klass,
        is_class,
        mi,
    })
}

// ---------------------------------------------------------------------------
// Marshaling helpers (the bounded-copy patterns of hostcall.c:1031-1083)
// ---------------------------------------------------------------------------

fn load_u32_le(bytes: &[u8], at: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(b)
}

fn load_u64_le(bytes: &[u8], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(b)
}

fn store_u32_le(dst: &mut [u8], at: usize, v: u32) {
    dst[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn store_u64_le(dst: &mut [u8], at: usize, v: u64) {
    dst[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn trace_dl() -> bool {
    // Matches C `getenv("TL_TRACE_DL")` presence test, empty included.
    std::env::var_os("TL_TRACE_DL").is_some()
}

fn cstr_lossy(p: *const c_char) -> String {
    if p.is_null() {
        return "(null)".to_string();
    }
    // SAFETY: a host-runtime selector-name C string, as in C's `%s`.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// Next SysV GP/stack source slot (`gp_src < 6 ? gp[gp_src++] :
/// stack_args[stk_src++]`, `hostcall.c:1064,1070`).
fn next_gp_source(ctx: &TlImpCtx, gp_src: &mut usize, stk_src: &mut usize) -> u64 {
    if *gp_src < CTX_GP_COUNT {
        let v = ctx.gp[*gp_src];
        *gp_src += 1;
        v
    } else {
        // SAFETY: caller stack-argument slots, as C reads them
        // (precondition: `stack_args` valid — see TODO 5).
        let v = unsafe { ptr::read(ctx.stack_args.add(*stk_src)) };
        *stk_src += 1;
        v
    }
}

/// Guest GP slot, spilling to the guest stack once `gpidx` hits 8
/// (`hostcall.c:1065-1066,1071-1072`).
fn push_gp_or_stack(
    gp: &mut [u64; GUEST_GP_COUNT],
    gpidx: &mut usize,
    stackbytes: &mut [u8; GUEST_STACK_CAP],
    nsb: &mut usize,
    v: u64,
) {
    if *gpidx < GUEST_GP_COUNT {
        gp[*gpidx] = v;
        *gpidx += 1;
    } else if *nsb + 8 <= GUEST_STACK_CAP {
        store_u64_le(stackbytes, *nsb, v);
        *nsb += 8;
    }
}

/// Guest FP slot for a scalar FP argument (zero-extended low 64
/// bits), spilling its 8 bytes to the guest stack past `v7`
/// (`hostcall.c:1059-1060`).
fn push_scalar_fp_or_stack(
    fp: &mut [u128; GUEST_FP_COUNT],
    fpidx: &mut usize,
    stackbytes: &mut [u8; GUEST_STACK_CAP],
    nsb: &mut usize,
    v: u64,
) {
    if *fpidx < GUEST_FP_COUNT {
        fp[*fpidx] = v as u128;
        *fpidx += 1;
    } else if *nsb + 8 <= GUEST_STACK_CAP {
        store_u64_le(stackbytes, *nsb, v);
        *nsb += 8;
    }
}

// ---------------------------------------------------------------------------
// The handler (hostcall.c:991-1121)
// ---------------------------------------------------------------------------

/// Core of `tl_trampoline_handler` over a borrowed context; the
/// `extern "C"` entry below is the asm-visible signature.
pub fn tl_trampoline_handler_impl(ctx: &mut TlImpCtx) {
    // --- two-interpretation _cmd resolution (hostcall.c:995-1006) ---
    struct Found {
        mi: GuestMethodInfo,
        guest: u64,
        sysv_sret: bool,
        selname: *const c_char,
    }
    let mut found: Option<Found> = None;
    // Interpretation A (no sret): self=gp[0], _cmd=gp[1]; accepted
    // only when the return is not a SysV sret.
    if let Some(t) = tl_try_trampoline_interp(ctx.gp[0], ctx.gp[1]) {
        if !tl_ret_is_sysv_sret(t.mi.types_bytes()) {
            let selname = sel_get_name(ctx.gp[1]);
            found = Some(Found {
                mi: t.mi,
                guest: t.guest,
                sysv_sret: false,
                selname,
            });
        }
    }
    // Interpretation B (sret): sret=gp[0], self=gp[1], _cmd=gp[2];
    // accepted only when the return is a SysV sret.
    if found.is_none() {
        if let Some(t) = tl_try_trampoline_interp(ctx.gp[1], ctx.gp[2]) {
            if tl_ret_is_sysv_sret(t.mi.types_bytes()) {
                let selname = sel_get_name(ctx.gp[2]);
                found = Some(Found {
                    mi: t.mi,
                    guest: t.guest,
                    sysv_sret: true,
                    selname,
                });
            }
        }
    }
    let found = match found {
        Some(found) => found,
        None => {
            if trace_dl() {
                eprintln!("tl-run: trampoline: no guest IMP for cmd gp1/gp2");
            }
            ctx.gp[0] = 0;
            ctx.gp[1] = 0;
            ctx.fp[0] = 0;
            return;
        }
    };
    let Found {
        mi,
        guest,
        sysv_sret,
        selname,
    } = found;
    let sretptr: u64 = if sysv_sret { ctx.gp[0] } else { 0 };

    // --- parse types: ret, self, cmd, args... (hostcall.c:1012-1020) ---
    let types = mi.types_bytes();
    let mut p = objc_skip_quals(types, 0);
    let rend = objc_type_end(types, p);
    let rl = (rend - p).min(255);
    let mut retcopy = [0u8; 256];
    retcopy[..rl].copy_from_slice(&types[p..p + rl]);
    // retcopy[rl] is the NUL terminator, backing `objc_classify` on it.
    let ret_slice: &[u8] = &retcopy[..rl];
    p = rend;
    for _ in 0..2 {
        p = objc_skip_digits(types, objc_skip_quals(types, p));
        if p >= types.len() {
            break;
        }
        p = objc_type_end(types, p);
    }
    let rti = objc_classify(ret_slice, 0);
    let guest_sret = rti.is_struct && !rti.is_fp_hfa && rti.size > 16;

    // --- stage guest arguments (hostcall.c:1021-1083) ---
    let mut gp = [0u64; GUEST_GP_COUNT];
    let mut fp = [0u128; GUEST_FP_COUNT];
    let mut stackbytes = [0u8; GUEST_STACK_CAP];
    let mut nsb: usize = 0;
    gp[0] = guest;
    let cmd_src: usize = if sysv_sret { 2 } else { 1 };
    gp[1] = ctx.gp[cmd_src];
    let mut gp_src: usize = if sysv_sret { 3 } else { 2 };
    let mut fp_src: usize = 0;
    let mut stk_src: usize = 0;
    let mut gpidx: usize = 2;
    let mut fpidx: usize = 0;
    let mut varargs = false;

    let mut sretbuf: Option<*mut u8> = None;
    let mut x8: u64 = 0;
    if guest_sret {
        if sysv_sret && sretptr != 0 {
            x8 = sretptr;
        } else {
            // SAFETY: constant zeroed allocation as in C; null on
            // failure leaves `x8 = 0` exactly as C's unchecked cast.
            let buf = unsafe { calloc(1, SRET_BUF_SIZE) } as *mut u8;
            x8 = buf as usize as u64;
            if !buf.is_null() {
                sretbuf = Some(buf);
            }
        }
    }

    while p < types.len() {
        p = objc_skip_digits(types, objc_skip_quals(types, p));
        if p >= types.len() {
            break;
        }
        if types[p] == b'.' {
            varargs = true;
            break;
        }
        let ti = objc_classify(types, p);
        let tend = objc_type_end(types, p);
        if ti.is_struct && ti.is_fp_hfa && ti.fp_leaves <= 4 {
            // Gather the SysV-side bytes of this HFA argument.
            let mut srcb = [0u8; GUEST_STACK_CAP];
            let cpsz = ti.size.min(GUEST_STACK_CAP);
            if ti.size <= 32 {
                let slots = (ti.size + 15) / 16;
                for slot in 0..slots {
                    if fp_src < GUEST_FP_COUNT {
                        let chunk = ctx.fp[fp_src].to_le_bytes();
                        srcb[slot * 16..slot * 16 + 16].copy_from_slice(&chunk);
                        fp_src += 1;
                    }
                }
            } else {
                for slot in 0..2 {
                    if fp_src >= GUEST_FP_COUNT {
                        break;
                    }
                    let chunk = ctx.fp[fp_src].to_le_bytes();
                    srcb[slot * 16..slot * 16 + 16].copy_from_slice(&chunk);
                    fp_src += 1;
                }
                let rem = cpsz - 32;
                if rem > 0 {
                    // SAFETY: SysV stack-arg bytes past the two xmm
                    // slots, as C copies them (TODO 5 precondition).
                    unsafe {
                        ptr::copy_nonoverlapping(
                            ctx.stack_args.add(stk_src) as *const u8,
                            srcb.as_mut_ptr().add(32),
                            rem,
                        );
                    }
                    stk_src += (rem + 7) / 8;
                }
            }
            if fpidx as i32 + ti.fp_leaves <= GUEST_FP_COUNT as i32 {
                // AAPCS-unpacked: one guest FP register per leaf.
                if ti.all_float && !ti.all_double {
                    for li in 0..ti.fp_leaves {
                        fp[fpidx] = load_u32_le(&srcb, li as usize * 4) as u128;
                        fpidx += 1;
                    }
                } else {
                    for li in 0..ti.fp_leaves {
                        fp[fpidx] = load_u64_le(&srcb, li as usize * 8) as u128;
                        fpidx += 1;
                    }
                }
            } else if nsb + cpsz <= GUEST_STACK_CAP {
                stackbytes[nsb..nsb + cpsz].copy_from_slice(&srcb[..cpsz]);
                nsb += (cpsz + 7) & !7;
            }
        } else if !ti.is_struct && ti.scalar_fp {
            let mut v: u64 = 0;
            if fp_src < GUEST_FP_COUNT {
                v = ctx.fp[fp_src] as u64;
                fp_src += 1;
            }
            push_scalar_fp_or_stack(&mut fp, &mut fpidx, &mut stackbytes, &mut nsb, v);
        } else if ti.is_struct && ti.size <= 16 {
            let slots = (ti.size + 7) / 8;
            for _ in 0..slots {
                let v = next_gp_source(ctx, &mut gp_src, &mut stk_src);
                push_gp_or_stack(&mut gp, &mut gpidx, &mut stackbytes, &mut nsb, v);
            }
        } else {
            // GP scalar, or a large struct passed by reference on
            // both sides: one GP slot straight through.
            let v = next_gp_source(ctx, &mut gp_src, &mut stk_src);
            push_gp_or_stack(&mut gp, &mut gpidx, &mut stackbytes, &mut nsb, v);
        }
        p = tend;
    }

    if varargs {
        while gp_src < CTX_GP_COUNT && gpidx < GUEST_GP_COUNT {
            gp[gpidx] = ctx.gp[gp_src];
            gpidx += 1;
            gp_src += 1;
        }
        while fp_src < GUEST_FP_COUNT && fpidx < GUEST_FP_COUNT {
            fp[fpidx] = ctx.fp[fp_src];
            fpidx += 1;
            fp_src += 1;
        }
        // Remaining stack slots -> guest stack. C quirk: `gpidx`
        // is tested but never advanced here, so this runs to
        // `stk_src == 64` or a full stack buffer.
        while gpidx < GUEST_GP_COUNT && stk_src < VARARGS_STACK_SLOTS {
            if nsb + 8 > GUEST_STACK_CAP {
                break;
            }
            // SAFETY: SysV stack-arg slots as in C (TODO 5).
            let v = unsafe { ptr::read(ctx.stack_args.add(stk_src)) };
            stk_src += 1;
            store_u64_le(&mut stackbytes, nsb, v);
            nsb += 8;
        }
    }

    // --- call the guest IMP (hostcall.c:1084) -----------------------
    // SAFETY: the staged arrays live for the whole call; the callee
    // reads `nsb` stack bytes and leaves its returns in global `cpu`.
    unsafe {
        guest_call_imp_regs(
            mi.imp,
            guest,
            gp.as_ptr(),
            fp.as_ptr(),
            stackbytes.as_ptr(),
            nsb as c_int,
            x8,
        );
    }
    let ret = guest_ret_regs();

    // --- return placement (hostcall.c:1085-1118) --------------------
    if sysv_sret && sretptr != 0 {
        if rti.is_struct && rti.is_fp_hfa {
            let mut packed = [0u8; SRET_HFA_PACK_CAP];
            if rti.all_float && !rti.all_double {
                for li in 0..rti.fp_leaves {
                    if li >= 4 {
                        break;
                    }
                    store_u32_le(
                        &mut packed,
                        li as usize * 4,
                        ret.v_lo[li as usize] as u32,
                    );
                }
            } else {
                for li in 0..rti.fp_leaves {
                    if li >= 4 {
                        break;
                    }
                    store_u64_le(&mut packed, li as usize * 8, ret.v_lo[li as usize]);
                }
            }
            let copy_len = rti.size.min(SRET_HFA_PACK_CAP);
            // SAFETY: the SysV caller's sret buffer, `rti.size`
            // bytes (capped at the 64-byte staging buffer) as in C.
            unsafe {
                ptr::copy_nonoverlapping(
                    packed.as_ptr(),
                    sretptr as *mut u8,
                    copy_len,
                );
            }
        } else if rti.is_struct && rti.size <= 16 {
            // SAFETY: SysV sret buffer, first eightbyte(s) as in C.
            unsafe {
                ptr::write(sretptr as *mut u64, ret.x0);
                if rti.size > 8 {
                    ptr::write((sretptr as *mut u64).add(1), ret.x1);
                }
            }
        }
        ctx.gp[0] = sretptr;
        ctx.gp[1] = 0;
        ctx.fp[0] = 0;
    } else if guest_sret && sretbuf.is_some() {
        // Plain-msgSend caller for a large-struct return: nothing
        // sensible fits in registers; hand back the buffer pointer.
        ctx.gp[0] = x8;
        ctx.gp[1] = 0;
        ctx.fp[0] = 0;
    } else {
        ctx.gp[0] = ret.x0;
        ctx.gp[1] = ret.x1;
        if rti.is_struct && rti.is_fp_hfa {
            let mut out_bytes = [0u8; 16];
            if rti.all_float && !rti.all_double {
                for li in 0..rti.fp_leaves {
                    if li >= 4 {
                        break;
                    }
                    store_u32_le(
                        &mut out_bytes,
                        li as usize * 4,
                        ret.v_lo[li as usize] as u32,
                    );
                }
            } else {
                for li in 0..rti.fp_leaves {
                    if li >= 2 {
                        break;
                    }
                    store_u64_le(&mut out_bytes, li as usize * 8, ret.v_lo[li as usize]);
                }
            }
            ctx.fp[0] = u128::from_le_bytes(out_bytes);
        } else {
            ctx.fp[0] = ret.v_lo[0] as u128 | ((ret.v0_hi as u128) << 64);
        }
    }

    if let Some(buf) = sretbuf {
        // SAFETY: the `calloc` buffer allocated above, freed once.
        unsafe { free(buf as *mut c_void) };
    }
    if trace_dl() {
        eprintln!(
            "tl-run: trampoline {} -> guest IMP {} done",
            cstr_lossy(selname),
            c_hex(mi.imp)
        );
    }
}

/// C `printf("%#lx", v)` rendering: `0x…` lowercase, but plain `0`
/// for zero (the `#` flag adds the prefix only for non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// `tl_trampoline_handler` (`hostcall.c:991`): C-ABI entry called by
/// `_tl_imp_trampoline` with the asm-built context on its stack
/// (`host_call.s:136`). Precondition, as in C: `ctx` is that live,
/// non-null, 192-byte block for the duration of the call.
#[no_mangle]
pub extern "C" fn tl_trampoline_handler(ctx: *mut TlImpCtx) {
    // SAFETY: the asm gate passes its own stack frame, non-null and
    // exclusively borrowed for the call (see precondition above).
    let ctx = unsafe { &mut *ctx };
    tl_trampoline_handler_impl(ctx);
}
