//! Slice 87 — guest ObjC method collection (`guest_collect_methods`) and
//! the mirror-class IMP trampoline stub (`tl_imp_trampoline`).
//!
//! C sources ported:
//! - `src/hostcall.c:904-955` — `guest_collect_methods`: walks the class
//!   chain (max 64 hops) from `start_node`, gathering per node the ro
//!   base method list followed by matching category lists (max 40 lists
//!   per node), parses small (12-byte, relative-offset) and large
//!   (absolute-pointer) entries, resolves each name slot to a selector
//!   string (direct C string, else `sel_t` deref), dedups by selector
//!   (first occurrence wins), applies the `"v@:"` type fallback, and
//!   stops at `maxout`.
//! - `src/hostcall.c:902` — `TlImpCtx { gp[6]; fp[8]; stack_args; al; }`,
//!   the 192-byte context the trampoline builds on the stack.
//! - `src/host_call.s:108-142` — `tl_imp_trampoline`: SysV entry saving
//!   `rdi/rsi/rdx/rcx/r8/r9` (gp[0..6]), `xmm0-7` (fp[0..8], `movaps`),
//!   stack-arg pointer (`rbp+16`) and entry `rax` (`al`), calling
//!   `tl_trampoline_handler(ctx)`, then returning `rax = gp[0]`,
//!   `rdx = gp[1]`, `xmm0 = fp[0]`.
//! - Dependencies ported locally (parameterised over memory, see below):
//!   `src/hostcall.c:384-390` `guest_read_objc_str`,
//!   `src/hostcall.c:401-407` `guest_read_cstr`, and
//!   `src/hostcall.c:369-370` `GuestCategory` / `g_gcats[4096]` /
//!   `g_ngcats` (storage stays C-owned; see TODO 2).
//! - Call-site context only (not ported): `src/hostcall.c:620-639`
//!   (`tl_mirror_class_for` collects both sides with `maxout = 1024` and
//!   registers `(void *)tl_imp_trampoline` as the IMP for every
//!   collected method) and `src/hostcall.c:991-1121`
//!   (`tl_trampoline_handler`, a separate slice; declared extern here).
//! - `src/tl.h:53-54` — `in_regions` / `rd_mem` declarations.
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - Order is base list, then categories in registration order, then
//!   entries in list order, then the superclass hop. Dedup is a linear
//!   `strcmp` scan over already-collected selectors: base beats
//!   category beats superclass, exactly as C.
//! - List headers are rejected when `cnt >= 100000`, when small and
//!   `entsize != 12`, or when large and `entsize < 24` (`entsize` is
//!   `w0 & 0xFFFF`; small is bit 31 of `w0`). Large entries stride by
//!   `entsize` but the bounds probe is always 24 bytes (12 when small).
//! - Small entries resolve name/types relative to `e` / `e+4` resp.
//!   (signed 32-bit offsets); the small IMP word at `e+8` is never read
//!   by the collector. Large entries read pointers at `e+0` / `e+8`.
//! - Name resolution is direct-string first, `sel_t` deref second —
//!   including the C quirk that a slot whose pointer bytes happen to
//!   start with printable ASCII yields that garbage as the selector
//!   and the deref is never tried. The deref requires `v != 0`,
//!   `v != namep`, and `in_regions(v, 1)`.
//! - `guest_read_objc_str` succeeds on a non-printable byte *after*
//!   printable prefix bytes, truncating there; it fails only when the
//!   first byte is bad/NUL or the pointer is out of regions.
//! - The kc (non-meta class) chain advances only while `kc` is in
//!   regions; a stale non-zero `kc` keeps matching categories (C
//!   quirk, preserved). When `class_method` is set, categories match
//!   against `kc`; otherwise against the walk node itself.
//! - Empty/unreadable type encodings fall back to `"v@:"`.
//! - `maxout` is re-checked at every hop, list, and entry boundary;
//!   an out-of-regions entry *breaks* its list loop (later lists and
//!   hops still run), while an invalid list header *skips* that list.
//! - `TlImpCtx` is exactly 192 bytes, 16-byte aligned (gp @0, fp @48,
//!   stack_args @176, al @184, no padding), and the asm fills every
//!   byte. Frame alignment: at entry `rsp % 16 == 8`, `push %rbp`
//!   restores 16-alignment, `sub $192` keeps it, so the ctx and every
//!   `movaps` slot are 16-aligned. `stack_args = rbp + 16` points at
//!   the first stack argument (past saved rbp and return address).
//! - `al` (entry `rax`, SysV vector-arg count) is stored faithfully
//!   even though `tl_trampoline_handler` never reads it.
//!
//! Deviations from the C (each marked `DEVIATION` in code):
//! - D1: type encodings are `String` via lossy UTF-8. C `strdup`s raw
//!   bytes. Selector names are unaffected (validated printable ASCII
//!   by `guest_read_objc_str`); real type encodings are ASCII.
//! - D2: `ro + 32` is read once; C evaluates `rd_mem(ro+32, 8)` in the
//!   condition and again for the assignment. `rd_mem` has no
//!   observable side effect here, so the result is identical.
//! - D3: the core returns `Vec<CollectedMethod>` instead of writing
//!   caller `char **` buffers with `strdup`. The C-ABI wrapper below
//!   (`guest_collect_methods`) restores the exact buffer/`strdup`
//!   contract, including writing a null `strdup` result through on
//!   OOM (unchecked, as in C) and leaving freeing to the caller.
//! - D4: the C-ABI wrapper returns 0 on null out-pointers (C would
//!   dereference them). `maxout <= 0` already returns 0 in C via the
//!   loop conditions and is preserved.
//! - D5: `global_asm!` is emitted only for `x86_64` + macOS (the only
//!   host this translator targets). Elsewhere only the
//!   `TL_IMP_TRAMPOLINE_ASM` const source below is available and
//!   `tl_imp_trampoline_ptr()` returns null. See TODO 4.
//! - D6 (minor): `guest_read_objc_str` with `bufsz == 0` returns
//!   `None`; C writes `buf[bufsz - 1]` (UB). All C call sites pass
//!   512, so this is unreachable in practice.
//!
//! Integration TODOs:
//! 1. `tl_trampoline_handler(*mut TlImpCtx)` (`hostcall.c:991`) is a
//!    separate slice. Wire its definition to the extern declaration
//!    below and delete the `#[cfg(test)]` stub in `mod tests`. At
//!    integration verify with `nm` that the asm's `_tl_trampoline_handler`
//!    call (Mach-O leading underscore) resolves to that definition.
//! 2. `g_gcats` / `g_ngcats` storage (`hostcall.c:370`, populated by
//!    `guest_category_register`) stays C-owned for now, snapshotted
//!    unlocked by the wrapper — the same posture as C, which also
//!    reads `g_gcats` without a lock in the collector. When the
//!    registry moves to Rust, replace the externs and
//!    `guest_category_register` together; do not define the statics
//!    in both languages.
//! 3. `rd_mem` / `in_regions` bodies stay with the memory slices.
//!    The collector calls `in_regions` pervasively; if slice 56's
//!    locking `in_regions` lands, audit that no caller holds
//!    `g_regions_lock` across a collect (mirror creation holds none
//!    today) or add a batch-locked variant.
//! 4. Verify the `global_asm!` block on x86_64-macOS: build, `nm`
//!    `_tl_imp_trampoline`, and check frame offsets against the
//!    `TlImpCtx` consts. For an ELF host the const source needs the
//!    usual conversions: drop the leading underscore, `.section .text`
//!    plus `.type ..., @function`, `.p2align 4` for `.align 4`.
//!    `.align 4` is a power-of-two exponent (16 bytes) on Mach-O.
//! 5. `tl_imp_trampoline_ptr()` consumers (`tl_mirror_class_for`,
//!    `hostcall.c:636`) must check for null on non-x86_64-macOS
//!    before registering it as an IMP; C passes the bare function
//!    pointer unconditionally.

use std::ffi::{c_char, c_int, c_void, CString};
use std::ptr;

// ---------------------------------------------------------------------------
// C interop: memory helpers, category registry, handler (storage C-owned)
// ---------------------------------------------------------------------------

extern "C" {
    /// `memory.c` / `tl.h:54`: fault-guarded guest read, zero-extended
    /// to `u64`; returns 0 on fault. `size` is a C `int`.
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `memory.c` / `tl.h:53`: is `[addr, addr+size)` inside one guest
    /// region?
    fn in_regions(addr: u64, size: u64) -> bool;
    /// libc `strdup` (null on allocation failure; unchecked, as in C).
    fn strdup(s: *const c_char) -> *mut c_char;

    /// `hostcall.c:370`: category registry storage (see TODO 2).
    static mut g_gcats: [GuestCategory; MAX_GUEST_CATS];
    /// `hostcall.c:370`: number of registered categories.
    static mut g_ngcats: c_int;

    /// `hostcall.c:991` — defined by the trampoline-handler slice
    /// (see TODO 1); called by the asm stub with the ctx pointer.
    fn tl_trampoline_handler(ctx: *mut TlImpCtx);
}

/// `hostcall.c:370` `#define` equivalent: `g_gcats[4096]`.
pub const MAX_GUEST_CATS: usize = 4096;

// ---------------------------------------------------------------------------
// Guest structures (hostcall.c:369, 902)
// ---------------------------------------------------------------------------

/// `hostcall.c:369` `typedef struct { uint64_t cls, inst_ml, class_ml; }`
/// — one registered guest category: the class it applies to and its
/// instance/class method lists (either may be 0).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestCategory {
    pub cls: u64,
    pub inst_ml: u64,
    pub class_ml: u64,
}

/// One collected method: selector name plus type encoding (never
/// empty; the C `"v@:"` fallback is applied during collection).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectedMethod {
    pub sel: String,
    pub types: String,
}

// ---------------------------------------------------------------------------
// Guest memory abstraction: C-backed in production, fake-backed in tests
// ---------------------------------------------------------------------------

/// The two memory operations the collector needs, mirroring the C
/// `rd_mem` / `in_regions` pair the original code calls directly.
pub trait GuestMem {
    /// `rd_mem(addr, size)`: little-endian zero-extended read.
    fn rd(&self, addr: u64, size: u64) -> u64;
    /// `in_regions(addr, size)`.
    fn in_regions(&self, addr: u64, size: u64) -> bool;
}

/// Production memory source: the C helpers from `memory.c`.
pub struct CGuestMem;

impl GuestMem for CGuestMem {
    fn rd(&self, addr: u64, size: u64) -> u64 {
        // SAFETY: same call the C collector makes; `rd_mem` is
        // fault-guarded in C and returns 0 on fault. `size` is one of
        // the collector's small constants (1/4/8/12/24/...), well
        // inside C `int`; larger values would truncate exactly as a
        // C call through the `int` parameter would.
        unsafe { rd_mem(addr, size as c_int) }
    }

    fn in_regions(&self, addr: u64, size: u64) -> bool {
        // SAFETY: plain-integer query of the C region registry.
        unsafe { in_regions(addr, size) }
    }
}

// ---------------------------------------------------------------------------
// String readers (hostcall.c:384-390 and 401-407)
// ---------------------------------------------------------------------------

/// Selector buffer size in the C collector (`char selbuf2[512]`).
pub const SEL_BUF_SIZE: usize = 512;
/// Type buffer size in the C collector (`char tbuf[256]`).
pub const TYPES_BUF_SIZE: usize = 256;
/// Fallback type encoding when the guest one is empty/unreadable
/// (C: `tbuf[0] ? tbuf : "v@:"`).
pub const DEFAULT_TYPES: &str = "v@:";

/// Port of `guest_read_objc_str` (`hostcall.c:384-390`): reads a
/// printable-ASCII guest string into at most `bufsz - 1` bytes.
/// `Some(s)` iff the C function returns 1, with `s` equal to its
/// buffer contents:
///
/// - null / out-of-regions pointer (`in_regions(ptr, 1)` fails): none;
/// - NUL at offset 0: none; otherwise the string before the NUL;
/// - byte outside `32..=126` at offset 0: none; at offset > 0: the
///   printable prefix before it (success, truncated);
/// - no terminator within `bufsz`: the first `bufsz - 1` bytes.
///
/// Bytes are re-read one at a time via `rd` exactly as C re-reads via
/// `rd_mem(ptr + i, 1)` (only the entry probe checks regions).
/// DEVIATION D6: `bufsz == 0` yields `None` (C is UB there).
pub fn guest_read_objc_str<M: GuestMem>(mem: &M, ptr: u64, bufsz: usize) -> Option<String> {
    if ptr == 0 || !mem.in_regions(ptr, 1) {
        return None;
    }
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i + 1 < bufsz {
        let c = mem.rd(ptr.wrapping_add(i as u64), 1) as u8;
        if c == 0 {
            break;
        }
        if !(32..=126).contains(&c) {
            if i == 0 {
                return None;
            }
            break;
        }
        out.push(c);
        i += 1;
    }
    if out.is_empty() {
        None
    } else {
        // SAFETY of unwrap: every pushed byte was checked into
        // 32..=126 above, i.e. plain ASCII, hence valid UTF-8.
        Some(String::from_utf8(out).unwrap())
    }
}

/// Port of `guest_read_cstr` (`hostcall.c:401-407`): copies up to
/// `bufsz - 1` bytes up to (excluding) the NUL, with no printable
/// check; empty string when `ptr` is null/out of regions. DEVIATION
/// D1: non-UTF-8 bytes become U+FFFD instead of surviving raw.
pub fn guest_read_cstr<M: GuestMem>(mem: &M, ptr: u64, bufsz: usize) -> String {
    if ptr == 0 || !mem.in_regions(ptr, 1) {
        return String::new();
    }
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i + 1 < bufsz {
        let c = mem.rd(ptr.wrapping_add(i as u64), 1) as u8;
        if c == 0 {
            break;
        }
        out.push(c);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// The collector (hostcall.c:904-955)
// ---------------------------------------------------------------------------

/// Superclass hops walked at most (`hops < 64`).
pub const MAX_COLLECT_HOPS: usize = 64;
/// Method lists gathered per node at most (`lists[40]`).
pub const MAX_METHOD_LISTS_PER_NODE: usize = 40;
/// List counts at or above this are rejected (`cnt >= 100000`).
pub const MAX_METHOD_COUNT: u32 = 100_000;
/// Required `entsize` of a small-entry list.
pub const SMALL_ENTSIZE: u32 = 12;
/// Minimum `entsize` of a large-entry list.
pub const LARGE_MIN_ENTSIZE: u32 = 24;

/// Resolve a method name slot to a selector string: the collector's
/// inline logic (`hostcall.c:932-940`, the resolution half of
/// `guest_sel_matches` at `:392-400`). Direct C string first; on
/// failure, one `sel_t` deref — requiring the slot value non-zero,
/// different from the slot itself, and in regions.
fn resolve_sel_name<M: GuestMem>(mem: &M, namep: u64) -> Option<String> {
    if let Some(s) = guest_read_objc_str(mem, namep, SEL_BUF_SIZE) {
        return Some(s);
    }
    if mem.in_regions(namep, 8) {
        let v = mem.rd(namep, 8);
        if v != 0 && v != namep && mem.in_regions(v, 1) {
            return guest_read_objc_str(mem, v, SEL_BUF_SIZE);
        }
    }
    None
}

/// Append every new method from one method list (`ml`) to `out`:
/// header validation, small/large entry parsing, selector
/// resolution, and first-wins dedup, stopping at `maxout` entries.
/// The entry `imp` is deliberately not read (the C collector drops
/// it; IMPs are resolved again at dispatch time).
fn collect_from_list<M: GuestMem>(mem: &M, ml: u64, out: &mut Vec<CollectedMethod>, maxout: usize) {
    if ml == 0 || !mem.in_regions(ml, 8) {
        return;
    }
    let w0 = mem.rd(ml, 4) as u32;
    let cnt = mem.rd(ml.wrapping_add(4), 4) as u32;
    let entsize = w0 & 0xFFFF;
    let small = ((w0 >> 16) & 0x8000) != 0;
    if cnt >= MAX_METHOD_COUNT
        || (small && entsize != SMALL_ENTSIZE)
        || (!small && entsize < LARGE_MIN_ENTSIZE)
    {
        return;
    }
    let stride = if small {
        SMALL_ENTSIZE as u64
    } else {
        entsize as u64
    };
    // Bounds probe width per C: 12 for small, 24 (not entsize) large.
    let entry_check: u64 = if small { SMALL_ENTSIZE as u64 } else { 24 };
    for i in 0..cnt {
        if out.len() >= maxout {
            break;
        }
        let e = ml
            .wrapping_add(8)
            .wrapping_add((i as u64).wrapping_mul(stride));
        if !mem.in_regions(e, entry_check) {
            break;
        }
        let (namep, typesp) = if small {
            let name_off = mem.rd(e, 4) as u32 as i32 as i64;
            let types_off = mem.rd(e.wrapping_add(4), 4) as u32 as i32 as i64;
            (
                e.wrapping_add_signed(name_off),
                e.wrapping_add(4).wrapping_add_signed(types_off),
            )
        } else {
            (mem.rd(e, 8), mem.rd(e.wrapping_add(8), 8))
        };
        let Some(sel) = resolve_sel_name(mem, namep) else {
            continue;
        };
        if sel.is_empty() {
            continue;
        }
        if out.iter().any(|m| m.sel == sel) {
            continue;
        }
        let tbuf = guest_read_cstr(mem, typesp, TYPES_BUF_SIZE);
        out.push(CollectedMethod {
            sel,
            types: if tbuf.is_empty() {
                DEFAULT_TYPES.to_string()
            } else {
                tbuf
            },
        });
    }
}

/// Port of `guest_collect_methods` (`hostcall.c:904-955`), core form:
/// walk from `start_node` up the superclass chain (`+8`), at each node
/// collecting the ro base list (`ro = *(node+32)`, list at `ro+32`)
/// then every matching category list, deduping by selector, until
/// `maxout` entries are collected or the chain ends / leaves guest
/// regions / exceeds 64 hops.
///
/// `kc_class` is the non-metaclass twin of `start_node`: category
/// matching for class methods (`class_method`) compares against the
/// kc chain, which advances in lockstep but only while in regions
/// (stale-kc quirk preserved; see header). `cats` is the category
/// registry snapshot (`g_gcats[..g_ngcats]` in C).
pub fn collect_guest_methods<M: GuestMem>(
    mem: &M,
    start_node: u64,
    kc_class: u64,
    class_method: bool,
    cats: &[GuestCategory],
    maxout: usize,
) -> Vec<CollectedMethod> {
    let mut out: Vec<CollectedMethod> = Vec::new();
    let mut node = start_node;
    let mut kc = kc_class;
    for _hop in 0..MAX_COLLECT_HOPS {
        if node == 0 || out.len() >= maxout {
            break;
        }
        if !mem.in_regions(node, 40) {
            break;
        }
        // Gather lists: base list first, then categories (cap 40).
        let mut lists = [0u64; MAX_METHOD_LISTS_PER_NODE];
        let mut nl = 0usize;
        let ro = mem.rd(node.wrapping_add(32), 8);
        if ro != 0 && mem.in_regions(ro, 64) {
            // DEVIATION D2: C reads `rd_mem(ro+32, 8)` twice (test +
            // assignment); one read is observably identical.
            let ml = mem.rd(ro.wrapping_add(32), 8);
            if ml != 0 {
                lists[nl] = ml;
                nl += 1;
            }
        }
        for cat in cats {
            if nl >= MAX_METHOD_LISTS_PER_NODE {
                break;
            }
            let cml = if class_method {
                if cat.cls == kc {
                    cat.class_ml
                } else {
                    0
                }
            } else if cat.cls == node {
                cat.inst_ml
            } else {
                0
            };
            if cml != 0 {
                lists[nl] = cml;
                nl += 1;
            }
        }
        for &ml in &lists[..nl] {
            if out.len() >= maxout {
                break;
            }
            collect_from_list(mem, ml, &mut out, maxout);
        }
        let sup = mem.rd(node.wrapping_add(8), 8);
        if kc != 0 && mem.in_regions(kc, 40) {
            kc = mem.rd(kc.wrapping_add(8), 8);
        }
        node = sup;
    }
    out
}

// ---------------------------------------------------------------------------
// C-ABI wrapper: drop-in for the C `guest_collect_methods` signature
// ---------------------------------------------------------------------------

/// Snapshot the C-owned category registry as a slice. The count is
/// clamped to the array capacity, as in slice 56's counter sync: a
/// corrupt `g_ngcats` then degrades to a full scan instead of an
/// out-of-bounds slice. Unlocked, exactly as the C collector reads
/// `g_gcats` / `g_ngcats` (see TODO 2).
fn cats_snapshot() -> &'static [GuestCategory] {
    let raw = unsafe { ptr::addr_of!(g_ngcats).read() };
    let n = if raw > 0 {
        (raw as usize).min(MAX_GUEST_CATS)
    } else {
        0
    };
    // SAFETY: `g_gcats` is a valid `[GuestCategory; MAX_GUEST_CATS]`
    // in C; `n` is clamped to its length; the same unlocked-read
    // posture as the C collector that this replaces.
    unsafe { std::slice::from_raw_parts(ptr::addr_of!(g_gcats[0]), n) }
}

fn guest_collect_methods_impl(
    start_node: u64,
    kc_class: u64,
    class_method: c_int,
    out_sels: *mut *mut c_char,
    out_types: *mut *mut c_char,
    maxout: c_int,
) -> c_int {
    // DEVIATION D4: C dereferences both out-pointers unconditionally.
    // (`maxout <= 0` returning 0 matches C's loop conditions.)
    if maxout <= 0 || out_sels.is_null() || out_types.is_null() {
        return 0;
    }
    let cats = cats_snapshot();
    let methods = collect_guest_methods(
        &CGuestMem,
        start_node,
        kc_class,
        class_method != 0,
        cats,
        maxout as usize,
    );
    for (i, m) in methods.iter().enumerate() {
        // Selector and types can contain no interior NUL (both
        // readers stop at the guest NUL; the fallback is a literal),
        // so `CString::new` cannot fail; `unwrap_or_default` keeps
        // a hypothetical failure from panicking across the FFI
        // boundary instead of aborting in place.
        let sel_c = CString::new(m.sel.as_str()).unwrap_or_default();
        let types_c = CString::new(m.types.as_str()).unwrap_or_default();
        // SAFETY: caller guarantees both arrays hold `maxout`
        // pointers (the C contract: `calloc(1024, sizeof(char *))`
        // at `hostcall.c:624`); `i < methods.len() <= maxout`.
        // `strdup` may return null on OOM and is written through
        // unchecked, exactly as C (DEVIATION D3).
        unsafe {
            ptr::write(out_sels.add(i), strdup(sel_c.as_ptr()));
            ptr::write(out_types.add(i), strdup(types_c.as_ptr()));
        }
    }
    methods.len() as c_int
}

/// C-ABI port of `guest_collect_methods` (`hostcall.c:904`): fills
/// `out_sels[..n]` / `out_types[..n]` with `strdup`ed strings the
/// caller owns and frees (as `tl_mirror_class_for` does), and
/// returns `n` — at most `maxout`. The C original is `static`; this
/// exported symbol takes its place at cutover (see TODO 2).
///
/// # Safety
/// `out_sels` and `out_types` must point to writable arrays of
/// `maxout` `*mut c_char` (or be null / `maxout <= 0`, yielding 0).
#[no_mangle]
pub unsafe extern "C" fn guest_collect_methods(
    start_node: u64,
    kc_class: u64,
    class_method: c_int,
    out_sels: *mut *mut c_char,
    out_types: *mut *mut c_char,
    maxout: c_int,
) -> c_int {
    // Forwarded to the impl, which performs the documented pointer
    // checks and writes before returning.
    guest_collect_methods_impl(
        start_node,
        kc_class,
        class_method,
        out_sels,
        out_types,
        maxout,
    )
}

// ---------------------------------------------------------------------------
// Trampoline context (hostcall.c:902) — 192 bytes, 16-byte aligned
// ---------------------------------------------------------------------------

/// Total ctx size: the asm's `subq $192, %rsp` frame slot.
pub const TL_IMP_CTX_SIZE: usize = 192;
/// `gp[0..6]` offset: SysV `rdi, rsi, rdx, rcx, r8, r9`.
pub const TL_IMP_CTX_GP_OFFSET: usize = 0;
/// `fp[0..8]` offset: SysV `xmm0..xmm7`, one 16-byte `movaps` slot each.
pub const TL_IMP_CTX_FP_OFFSET: usize = 48;
/// `stack_args` offset: `leaq 16(%rbp)` stored here.
pub const TL_IMP_CTX_STACK_ARGS_OFFSET: usize = 176;
/// `al` offset: entry `rax` stored here.
pub const TL_IMP_CTX_AL_OFFSET: usize = 184;

/// `hostcall.c:902` `typedef struct { uint64_t gp[6]; unsigned
/// __int128 fp[8]; uint64_t *stack_args; uint64_t al; } TlImpCtx;`
///
/// Layout is load-bearing: the asm stub writes gp at 0..48, the eight
/// `xmm` saves at 48..176, the stack-arg pointer at 176 and `al` at
/// 184, and the handler reads/writes the same offsets back. `u128`
/// gives `fp` its 16-byte alignment; 48 + 8*16 = 176 leaves no
/// padding before `stack_args`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TlImpCtx {
    pub gp: [u64; 6],
    pub fp: [u128; 8],
    pub stack_args: *mut u64,
    pub al: u64,
}

const _: () = assert!(std::mem::size_of::<TlImpCtx>() == TL_IMP_CTX_SIZE);
const _: () = assert!(std::mem::align_of::<TlImpCtx>() == 16);
const _: () = assert!(std::mem::offset_of!(TlImpCtx, gp) == TL_IMP_CTX_GP_OFFSET);
const _: () = assert!(std::mem::offset_of!(TlImpCtx, fp) == TL_IMP_CTX_FP_OFFSET);
const _: () = assert!(std::mem::offset_of!(TlImpCtx, stack_args) == TL_IMP_CTX_STACK_ARGS_OFFSET);
const _: () = assert!(std::mem::offset_of!(TlImpCtx, al) == TL_IMP_CTX_AL_OFFSET);
const _: () = assert!(std::mem::size_of::<GuestCategory>() == 24);

// ---------------------------------------------------------------------------
// The trampoline stub (host_call.s:108-142)
// ---------------------------------------------------------------------------
//
// Choice (DEVIATION D5): the stub is emitted with a real
// `global_asm!` block — verbatim AT&T-syntax transcription of
// `host_call.s:112-142` — gated to `x86_64` + macOS, the only host
// ABI this translator runs on (SysV registers, Mach-O symbol
// underscore, `.section __TEXT,__text`). On every other target the
// same source is carried as the `TL_IMP_TRAMPOLINE_ASM` const for
// audit/porting and `tl_imp_trampoline_ptr()` returns null; see
// TODO 4 for the ELF conversions. Keep the const and the
// `global_asm!` literal byte-identical.

/// Verbatim `tl_imp_trampoline` asm source (`host_call.s:112-142`,
/// Mach-O form). Identical to the `global_asm!` block below; see the
/// choice note above.
pub const TL_IMP_TRAMPOLINE_ASM: &str = r##".section __TEXT,__text
.globl _tl_imp_trampoline
.align 4
_tl_imp_trampoline:
	pushq	%rbp
	movq	%rsp,%rbp
	subq	$192,%rsp
	movq	%rdi,0(%rsp)
	movq	%rsi,8(%rsp)
	movq	%rdx,16(%rsp)
	movq	%rcx,24(%rsp)
	movq	%r8,32(%rsp)
	movq	%r9,40(%rsp)
	movaps	%xmm0,48(%rsp)
	movaps	%xmm1,64(%rsp)
	movaps	%xmm2,80(%rsp)
	movaps	%xmm3,96(%rsp)
	movaps	%xmm4,112(%rsp)
	movaps	%xmm5,128(%rsp)
	movaps	%xmm6,144(%rsp)
	movaps	%xmm7,160(%rsp)
	movq	%rax,184(%rsp)
	leaq	16(%rbp),%rax
	movq	%rax,176(%rsp)
	movq	%rsp,%rdi
	call	_tl_trampoline_handler
	movq	0(%rsp),%rax
	movq	8(%rsp),%rdx
	movaps	48(%rsp),%xmm0
	addq	$192,%rsp
	popq	%rbp
	ret
"##;

/// Emit `_tl_imp_trampoline` (Mach-O spelling of the Rust extern
/// below) into `__TEXT,__text`. `call _tl_trampoline_handler`
/// resolves against the handler slice's definition (TODO 1).
#[cfg(any())] // disabled: tl_imp_trampoline is assembled from src/host_call.s by build.rs
std::arch::global_asm!(
    r##".section __TEXT,__text
.globl _tl_imp_trampoline
.align 4
_tl_imp_trampoline:
	pushq	%rbp
	movq	%rsp,%rbp
	subq	$192,%rsp
	movq	%rdi,0(%rsp)
	movq	%rsi,8(%rsp)
	movq	%rdx,16(%rsp)
	movq	%rcx,24(%rsp)
	movq	%r8,32(%rsp)
	movq	%r9,40(%rsp)
	movaps	%xmm0,48(%rsp)
	movaps	%xmm1,64(%rsp)
	movaps	%xmm2,80(%rsp)
	movaps	%xmm3,96(%rsp)
	movaps	%xmm4,112(%rsp)
	movaps	%xmm5,128(%rsp)
	movaps	%xmm6,144(%rsp)
	movaps	%xmm7,160(%rsp)
	movq	%rax,184(%rsp)
	leaq	16(%rbp),%rax
	movq	%rax,176(%rsp)
	movq	%rsp,%rdi
	call	_tl_trampoline_handler
	movq	0(%rsp),%rax
	movq	8(%rsp),%rdx
	movaps	48(%rsp),%xmm0
	addq	$192,%rsp
	popq	%rbp
	ret
"##, options(att_syntax)
);

/// The asm-defined trampoline entry, as an opaque IMP-shaped
/// function (its real signature is the SysV variadic IMP convention;
/// mirror registration passes it as a bare code pointer, exactly as
/// C casts `(void *)tl_imp_trampoline` at `hostcall.c:636`).
#[cfg(all(target_arch = "x86_64", target_os = "macos"))]
extern "C" {
    fn tl_imp_trampoline();
}

/// Address of `_tl_imp_trampoline` for IMP registration
/// (`class_addMethod` target), or null where the stub is not emitted
/// (see DEVIATION D5 / TODO 5 — callers must check).
#[cfg(all(target_arch = "x86_64", target_os = "macos"))]
pub fn tl_imp_trampoline_ptr() -> *const c_void {
    // SAFETY: `tl_imp_trampoline` is defined by the `global_asm!`
    // block above in this crate; taking its address references a
    // real code symbol. It is only ever called by the ObjC runtime
    // as an IMP with SysV arguments, never invoked from Rust.
    unsafe { tl_imp_trampoline as usize as *const c_void }
}

#[cfg(not(all(target_arch = "x86_64", target_os = "macos")))]
pub fn tl_imp_trampoline_ptr() -> *const c_void {
    ptr::null()
}

// ---------------------------------------------------------------------------
// Tests: collector logic over a fake linear guest image, ctx layout,
// and the asm source. The C-backed wrapper and the global-asm symbol
// are exercised at integration (TODOs 1/2/4); the `#[cfg(test)]`
// handler stub below only lets an x86_64-macOS test binary link —
// it is never the real handler.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Linear fake guest memory covering `[BASE, BASE + len)`.
    const BASE: u64 = 0x1000_0000;
    const FAKE_SIZE: usize = 0x8000;

    struct FakeMem {
        data: Vec<u8>,
    }

    impl FakeMem {
        fn new(size: usize) -> Self {
            Self {
                data: vec![0; size],
            }
        }
        fn put(&mut self, addr: u64, bytes: &[u8]) {
            let off = (addr - BASE) as usize;
            self.data[off..off + bytes.len()].copy_from_slice(bytes);
        }
        fn put_u32(&mut self, addr: u64, v: u32) {
            self.put(addr, &v.to_le_bytes());
        }
        fn put_u64(&mut self, addr: u64, v: u64) {
            self.put(addr, &v.to_le_bytes());
        }
        fn put_str(&mut self, addr: u64, s: &str) {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            self.put(addr, &b);
        }
        /// Class/metaclass node: superclass at +8, ro at +32.
        fn put_klass(&mut self, addr: u64, sup: u64, ro: u64) {
            self.put_u64(addr + 8, sup);
            self.put_u64(addr + 32, ro);
        }
        /// ro struct whose method list pointer sits at +32.
        fn put_ro(&mut self, ro: u64, ml: u64) {
            self.put_u64(ro + 32, ml);
        }
        /// Large-entry list: header (entsize 24, flags 0) + entries
        /// of (namep, typesp, imp=0). The collector ignores imp.
        fn put_large_list(&mut self, ml: u64, entries: &[(u64, u64)]) {
            self.put_u32(ml, 24);
            self.put_u32(ml + 4, entries.len() as u32);
            for (i, &(namep, typesp)) in entries.iter().enumerate() {
                let e = ml + 8 + i as u64 * 24;
                self.put_u64(e, namep);
                self.put_u64(e + 8, typesp);
                self.put_u64(e + 16, 0);
            }
        }
        /// Small-entry list: header (entsize 12, small flag bit 31)
        /// + 12-byte entries with offsets relative to e (name) and
        /// e+4 (types), as `objc_method_list` small entries encode.
        fn put_small_list(&mut self, ml: u64, entries: &[(u64, u64)]) {
            self.put_u32(ml, 0x8000_000C);
            self.put_u32(ml + 4, entries.len() as u32);
            for (i, &(namep, typesp)) in entries.iter().enumerate() {
                let e = ml + 8 + i as u64 * 12;
                self.put_u32(e, (namep as i64 - e as i64) as i32 as u32);
                self.put_u32(e + 4, (typesp as i64 - (e + 4) as i64) as i32 as u32);
                self.put_u32(e + 8, 0);
            }
        }
    }

    impl GuestMem for FakeMem {
        fn rd(&self, addr: u64, size: u64) -> u64 {
            let off = addr.wrapping_sub(BASE) as usize;
            let mut v = 0u64;
            for i in 0..size as usize {
                if let Some(&b) = self.data.get(off + i) {
                    v |= (b as u64) << (8 * i);
                }
            }
            v
        }
        fn in_regions(&self, addr: u64, size: u64) -> bool {
            match addr.checked_sub(BASE) {
                Some(off) => match off.checked_add(size) {
                    Some(end) => end <= self.data.len() as u64,
                    None => false,
                },
                None => false,
            }
        }
    }

    /// Test-only stand-in so an x86_64-macOS test binary links the
    /// trampoline's `call _tl_trampoline_handler`. Not the handler.
    #[no_mangle]
    pub extern "C" fn tl_trampoline_handler(_ctx: *mut TlImpCtx) {}

    /// Instance-side sample: subclass with base + category lists and
    /// a superclass with a small-entry list. `shared` appears at
    /// every level (dedup), `catMeth` resolves via a `sel_t` slot,
    /// and the base `shared` entry has typesp 0 (fallback check).
    fn sample_instance() -> (FakeMem, Vec<GuestCategory>) {
        let (k1, k2) = (BASE + 0x1000, BASE + 0x2000);
        let (ro1, ro2) = (BASE + 0x1100, BASE + 0x2100);
        let (ml1, mlcat, ml2) = (BASE + 0x1200, BASE + 0x1300, BASE + 0x2200);
        let s_init = BASE + 0x3000;
        let s_shared = BASE + 0x3020;
        // Low byte of the slot target is 0x00 as an *address*; the
        // string content starts with 'c'. The slot's own bytes read
        // directly start with 0x00 and fail, forcing the deref path.
        let s_cat = BASE + 0x3100;
        let slot_cat = BASE + 0x3200;
        let s_super = BASE + 0x3220;
        let t_init = BASE + 0x3400;
        let t_cat = BASE + 0x3420;
        let t_super = BASE + 0x3440;

        let mut m = FakeMem::new(FAKE_SIZE);
        m.put_str(s_init, "init");
        m.put_str(s_shared, "shared");
        m.put_str(s_cat, "catMeth");
        m.put_str(s_super, "superOnly");
        m.put_str(t_init, "@@:");
        m.put_str(t_cat, "v@:@");
        m.put_str(t_super, "B@:");
        m.put_u64(slot_cat, s_cat);
        m.put_klass(k1, k2, ro1);
        m.put_ro(ro1, ml1);
        m.put_klass(k2, 0, ro2);
        m.put_ro(ro2, ml2);
        m.put_large_list(ml1, &[(s_init, t_init), (s_shared, 0)]);
        m.put_large_list(mlcat, &[(slot_cat, t_cat), (s_shared, t_init)]);
        m.put_small_list(ml2, &[(s_super, t_super), (s_shared, t_init)]);

        let cats = vec![GuestCategory {
            cls: k1,
            inst_ml: mlcat,
            class_ml: 0,
        }];
        (m, cats)
    }

    #[test]
    fn collects_base_then_category_then_superclass_with_dedup() {
        let (m, cats) = sample_instance();
        let out = collect_guest_methods(&m, BASE + 0x1000, BASE + 0x1000, false, &cats, 1024);
        let got: Vec<(&str, &str)> = out
            .iter()
            .map(|c| (c.sel.as_str(), c.types.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("init", "@@:"),
                // Base `shared` wins over both later copies, and its
                // typesp 0 keeps the "v@:" fallback.
                ("shared", "v@:"),
                // Via the sel_t slot deref (small-list and direct
                // paths covered by the other entries).
                ("catMeth", "v@:@"),
                ("superOnly", "B@:"),
            ]
        );
    }

    #[test]
    fn maxout_caps_entries_and_zero_means_none() {
        let (m, cats) = sample_instance();
        let out = collect_guest_methods(&m, BASE + 0x1000, BASE + 0x1000, false, &cats, 2);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].sel, "shared");
        assert!(collect_guest_methods(&m, BASE + 0x1000, BASE + 0x1000, false, &cats, 0).is_empty());
    }

    #[test]
    fn class_method_categories_match_the_kc_chain_not_the_walk() {
        // Walk nodes are metaclasses; kc chain is the real classes.
        let (meta1, meta2) = (BASE + 0x1500, BASE + 0x1600);
        let (kc1, kc2) = (BASE + 0x1700, BASE + 0x1800);
        let (ro_m1, ro_m2) = (BASE + 0x1540, BASE + 0x1640);
        let ml_m1 = BASE + 0x1580;
        let ml_m2 = BASE + 0x1680;
        let ml_sup_cat = BASE + 0x1900;
        let ml_inst_cat = BASE + 0x1980;
        let s_meta = BASE + 0x3000;
        let s_supcat = BASE + 0x3020;
        let s_inst = BASE + 0x3040;
        let t = BASE + 0x3400;

        let mut m = FakeMem::new(FAKE_SIZE);
        m.put_str(s_meta, "metaMeth");
        m.put_str(s_supcat, "superClassCat");
        m.put_str(s_inst, "instMeth");
        m.put_str(t, "@@:");
        m.put_klass(meta1, meta2, ro_m1);
        m.put_ro(ro_m1, ml_m1);
        m.put_klass(meta2, 0, ro_m2);
        m.put_ro(ro_m2, ml_m2);
        m.put_klass(kc1, kc2, 0);
        m.put_klass(kc2, 0, 0);
        m.put_large_list(ml_m1, &[(s_meta, t)]);
        m.put_large_list(ml_m2, &[]);
        m.put_large_list(ml_sup_cat, &[(s_supcat, t)]);
        m.put_large_list(ml_inst_cat, &[(s_inst, t)]);

        let cats = vec![
            GuestCategory {
                cls: kc2,
                inst_ml: 0,
                class_ml: ml_sup_cat,
            },
            GuestCategory {
                cls: kc1,
                inst_ml: ml_inst_cat,
                class_ml: 0,
            },
        ];

        // Class side: kc1's instance category is ignored; the
        // category registered on superclass kc2 (class_ml) is found
        // on the second hop via the kc chain.
        let out = collect_guest_methods(&m, meta1, kc1, true, &cats, 16);
        let sels: Vec<&str> = out.iter().map(|c| c.sel.as_str()).collect();
        assert_eq!(sels, ["metaMeth", "superClassCat"]);

        // Instance side over the same walk: categories match the
        // metaclass walk nodes, so neither category fires.
        let out = collect_guest_methods(&m, meta1, kc1, false, &cats, 16);
        let sels: Vec<&str> = out.iter().map(|c| c.sel.as_str()).collect();
        assert_eq!(sels, ["metaMeth"]);
    }

    #[test]
    fn invalid_list_headers_are_skipped_and_oob_entry_breaks() {
        let k = BASE + 0x1000;
        let ro = BASE + 0x1100;
        let ml_bad_cnt = BASE + 0x1200;
        let ml_bad_small = BASE + 0x1300;
        let ml_bad_stride = BASE + 0x1400;
        let ml_good = BASE + 0x1500;
        let s_good = BASE + 0x3000;
        let s_other = BASE + 0x3020;

        let mut m = FakeMem::new(FAKE_SIZE);
        m.put_str(s_good, "goodSel");
        m.put_str(s_other, "otherSel");
        m.put_klass(k, 0, ro);
        // cnt >= 100000: whole list skipped even though entry 0 is
        // perfectly readable.
        m.put_ro(ro, ml_bad_cnt);
        m.put_u32(ml_bad_cnt, 24);
        m.put_u32(ml_bad_cnt + 4, 100_000);
        m.put_u64(ml_bad_cnt + 8, s_other);
        // Small flag set but entsize 24 (!= 12): skipped.
        m.put_u32(ml_bad_small, 0x8000_0018);
        m.put_u32(ml_bad_small + 4, 1);
        m.put_u64(ml_bad_small + 8, s_other);
        // Large with entsize 16 (< 24): skipped.
        m.put_u32(ml_bad_stride, 16);
        m.put_u32(ml_bad_stride + 4, 1);
        m.put_u64(ml_bad_stride + 8, s_other);
        m.put_large_list(ml_good, &[(s_good, 0)]);

        let cats = vec![
            GuestCategory {
                cls: k,
                inst_ml: ml_bad_small,
                class_ml: 0,
            },
            GuestCategory {
                cls: k,
                inst_ml: ml_bad_stride,
                class_ml: 0,
            },
            GuestCategory {
                cls: k,
                inst_ml: ml_good,
                class_ml: 0,
            },
        ];
        let out = collect_guest_methods(&m, k, k, false, &cats, 16);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].sel, "goodSel");

        // Entry past the end of regions: header fits (last 8 bytes)
        // but entry 0 fails the 24-byte probe and breaks the loop.
        let mut m2 = FakeMem::new(0x1000);
        let (k2, ro2) = (BASE + 0x100, BASE + 0x200);
        let ml_end = BASE + 0xFF8;
        m2.put_klass(k2, 0, ro2);
        m2.put_ro(ro2, ml_end);
        m2.put_u32(ml_end, 24);
        m2.put_u32(ml_end + 4, 1);
        assert!(collect_guest_methods(&m2, k2, k2, false, &[], 16).is_empty());
    }

    #[test]
    fn per_node_list_cap_is_40() {
        let k = BASE + 0x0800;
        let mut m = FakeMem::new(FAKE_SIZE);
        m.put_klass(k, 0, 0); // no ro: lists come only from categories
        let mut cats = Vec::new();
        for i in 0..45u64 {
            let ml = BASE + 0x1000 + i * 0x80;
            let sel_addr = BASE + 0x4000 + i * 0x20;
            m.put_str(sel_addr, &format!("m{i}"));
            m.put_large_list(ml, &[(sel_addr, 0)]);
            cats.push(GuestCategory {
                cls: k,
                inst_ml: ml,
                class_ml: 0,
            });
        }
        let out = collect_guest_methods(&m, k, k, false, &cats, 1024);
        assert_eq!(out.len(), MAX_METHOD_LISTS_PER_NODE);
        assert_eq!(out[0].sel, "m0");
        assert_eq!(out[39].sel, "m39");
    }

    #[test]
    fn objc_str_and_cstr_semantics_match_c() {
        let mut m = FakeMem::new(0x1000);
        // Printable prefix then 0x01 then more text then NUL.
        m.put(BASE + 0x100, &[b'a', b'b', 0x01, b'c', 0]);
        assert_eq!(
            guest_read_objc_str(&m, BASE + 0x100, 512).as_deref(),
            Some("ab"),
            "bad byte after prefix truncates but succeeds"
        );
        assert_eq!(guest_read_cstr(&m, BASE + 0x100, 256), "ab\u{1}c");
        // Bad first byte, empty string, null, out of regions: fail.
        m.put(BASE + 0x200, &[0x01, b'a', 0]);
        assert_eq!(guest_read_objc_str(&m, BASE + 0x200, 512), None);
        m.put(BASE + 0x300, &[0]);
        assert_eq!(guest_read_objc_str(&m, BASE + 0x300, 512), None);
        assert_eq!(guest_read_objc_str(&m, 0, 512), None);
        assert_eq!(guest_read_objc_str(&m, BASE + 0x2000, 512), None);
        // No NUL within the buffer: truncated success at bufsz-1.
        let run = vec![b'a'; 600];
        m.put(BASE + 0x400, &run);
        let s = guest_read_objc_str(&m, BASE + 0x400, 512).unwrap();
        assert_eq!(s.len(), SEL_BUF_SIZE - 1);
        assert!(s.bytes().all(|b| b == b'a'));
        // guest_read_cstr honours bufsz-1 as well, empty on null.
        assert_eq!(guest_read_cstr(&m, BASE + 0x100, 4), "ab\u{1}");
        assert_eq!(guest_read_cstr(&m, 0, 256), "");
    }

    #[test]
    fn ctx_layout_is_192_bytes_16_aligned_with_asm_offsets() {
        assert_eq!(std::mem::size_of::<TlImpCtx>(), 192);
        assert_eq!(std::mem::align_of::<TlImpCtx>(), 16);
        assert_eq!(std::mem::offset_of!(TlImpCtx, gp), 0);
        assert_eq!(std::mem::offset_of!(TlImpCtx, fp), 48);
        assert_eq!(std::mem::offset_of!(TlImpCtx, stack_args), 176);
        assert_eq!(std::mem::offset_of!(TlImpCtx, al), 184);
        assert_eq!(std::mem::size_of::<GuestCategory>(), 24);
    }

    #[test]
    fn trampoline_asm_source_carries_the_frame_and_offsets() {
        let a = TL_IMP_TRAMPOLINE_ASM;
        for needle in [
            ".globl _tl_imp_trampoline",
            "subq\t$192,%rsp",
            "movq\t%rdi,0(%rsp)",
            "movq\t%r9,40(%rsp)",
            "movaps\t%xmm0,48(%rsp)",
            "movaps\t%xmm7,160(%rsp)",
            "movq\t%rax,184(%rsp)",
            "leaq\t16(%rbp),%rax",
            "movq\t%rax,176(%rsp)",
            "call\t_tl_trampoline_handler",
            "movq\t0(%rsp),%rax",
            "movq\t8(%rsp),%rdx",
            "movaps\t48(%rsp),%xmm0",
            "addq\t$192,%rsp",
        ] {
            assert!(a.contains(needle), "asm source missing: {needle}");
        }
    }
}
