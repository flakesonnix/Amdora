//! Slice 81 — guest-native ObjC `msgSend` dispatch: receiver
//! classification, method-list scan, and superclass-chain lookup.
//!
//! C sources ported:
//! - `src/hostcall.c:384-390` — `guest_read_objc_str`: printable-ASCII
//!   (32..=126) guest string read into a caller buffer, with the
//!   final-byte NUL termination (`buf[bufsz-1] = 0` after the loop).
//! - `src/hostcall.c:391-400` — `guest_sel_matches`: selector name-slot
//!   match, direct C string first, then one level of `sel_t` deref.
//! - `src/hostcall.c:401-407` — `guest_read_cstr`: unchecked guest
//!   C-string read (method type encodings) into a caller buffer.
//! - `src/hostcall.c:408` — `GuestMethodInfo { imp, types[256] }`.
//! - `src/hostcall.c:409-435` — `guest_scan_method_list`: small
//!   (`entsize == 12`, flag `0x8000` in the high word of `w0`,
//!   entry-relative fields) and large (absolute 24-byte entries)
//!   method lists.
//! - `src/hostcall.c:436-462` — `guest_lookup_method2` and the legacy
//!   `guest_lookup_method` wrapper: `start_node` chain walk, base
//!   list per node, category lists per node, parallel `kc` chain for
//!   class methods, and the `host_super_out` exit.
//! - `src/hostcall.c:369-379` — `GuestCategory` and
//!   `guest_category_register` (storage adapted; see TODOs).
//! - `src/hostcall.c:1124-1127` — the `is_super` / `is_stret` name
//!   flags and the `objc_super` receiver resolution entering dispatch.
//! - `src/hostcall.c:1136-1153` — the guest-dispatch entry inside
//!   `try_msgsend`: guest gate `in_regions(isa, 1)`, `recv_is_class`
//!   via the `ro` + name heuristic, and the `klass` / `start_node`
//!   computation including the `is_super` start-node handling.
//!
//! Guest ObjC layout used (all offsets from the C reads above):
//! `class + 0` isa, `class + 8` superclass, `class + 32` `class_ro_t*`;
//! `class_ro_t + 24` name, `class_ro_t + 32` base method list;
//! `category + 8` cls, `+ 16` instance methods, `+ 24` class methods;
//! `objc_super + 0` self, `+ 8` superclass.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - `guest_read_objc_str`: fails (buffer untouched) on null /
//!   out-of-region pointer and on a non-printable or empty first byte;
//!   a non-printable byte after some output truncates successfully;
//!   the last buffer byte is always forced to NUL after the loop, so
//!   an over-long string is truncated to `bufsz - 1` chars and the
//!   result is still NUL-terminated (and still counts as success).
//! - `guest_read_cstr` zeroes `buf[0]` first and copies any byte
//!   (NUL included) up to `bufsz - 1`, then forces the final NUL.
//! - `guest_sel_matches` tries the name slot as a string, then reads
//!   it as a pointer and retries — refusing a self-pointer.
//! - Method-list rejection: `cnt >= 100000`, small with
//!   `entsize != 12`, or large with `entsize < 24`. An entry outside
//!   the guest regions (`12` / `24` byte probe) *breaks* the scan.
//!   Small entries are relative to their own field address.
//!   `out` is written only on a match.
//! - Lookup checks the node's base list *before* its category lists
//!   (registration order), at most 64 hops. `host_super_out` is set
//!   only when the walk reaches a node outside the guest regions;
//!   ending on a null superclass or by hop exhaustion leaves it
//!   untouched. Class-method categories match against the parallel
//!   `kc` chain, which advances only while `kc` is itself a guest
//!   node — a non-guest `kc` stays frozen and keeps matching.
//! - `recv_is_class` is a heuristic: the receiver's `+32` slot must
//!   look like a `class_ro_t` with a readable name. Also, for
//!   `is_super`, `klass` is overwritten with `start_node` whenever
//!   `start_node` is a readable non-null pointer (including the
//!   class-receiver case, where `klass` becomes the superclass's
//!   metaclass). Both quirks are preserved verbatim.
//!
//! Integration TODOs:
//! - Callers (the `try_msgsend` replacement at `hostcall.c:1136`)
//!   resolve `recv` first (`guest_msg_recv`) and must handle the nil
//!   receiver themselves, as C does at `hostcall.c:1134`, before
//!   classifying. `classify_guest_receiver` folds that nil case and
//!   the non-guest `isa` gate into `None`.
//! - Not ported: the rest of `try_msgsend` (`alloc`/`new` fast path,
//!   NSObject-ish fallbacks, `host_super` host dispatch, argument
//!   marshaling, `guest_call_imp`), the host-side `tl_recv_is_class`
//!   (`hostcall.c:281-285`, needs the libobjc fn pointers from
//!   `objc_rt_init`), the guest SEL name extraction and
//!   `sel_registerName` (`hostcall.c:1130-1133`), and the
//!   `g_gclasses` class registry.
//! - Category storage: C keeps unsynchronized file-static globals
//!   (`g_gcats[4096]` / `g_ngcats`, `hostcall.c:370`). This slice
//!   provides a `GuestCategories` value passed by slice to the core,
//!   plus a mutex-guarded process-global mirror
//!   (`guest_category_register`, `guest_lookup_method2_global`) for
//!   drop-in call sites. Unify one storage at integration; the core
//!   takes `&[GuestCategory]` either way.
//! - Merge the locally defined `GuestMethodInfo` / `GuestCategory`
//!   and the `in_regions` / `rd_mem` externs with the shared
//!   definitions of the memory slices; `HostGuestMemory` is the
//!   binding point (real `rd_mem` slow path can exit 139 on a fault,
//!   exactly as in C — the C code only reads after `in_regions`
//!   probes, and this port keeps those probes).

use std::ffi::c_int;
use std::sync::{Mutex, MutexGuard};

// ---------------------------------------------------------------------------
// Constants: guest ObjC offsets and C limits (hostcall.c transport)
// ---------------------------------------------------------------------------

/// `class + 0`: isa pointer (`rd_mem(recv, 8)`, hostcall.c:1136).
pub const CLASS_ISA_OFF: u64 = 0;
/// `class + 8`: superclass pointer (hostcall.c:453, 1149).
pub const CLASS_SUPER_OFF: u64 = 8;
/// `class + 32`: `class_ro_t*` (hostcall.c:356, 442, 1140).
pub const CLASS_RO_OFF: u64 = 32;
/// `class_ro_t + 24`: class name pointer (hostcall.c:358, 1144).
pub const RO_NAME_OFF: u64 = 24;
/// `class_ro_t + 32`: base method list (hostcall.c:444).
pub const RO_METHODS_OFF: u64 = 32;
/// `category + 8`: target class (hostcall.c:373).
pub const CATEGORY_CLS_OFF: u64 = 8;
/// `category + 16`: instance method list (hostcall.c:375).
pub const CATEGORY_INST_ML_OFF: u64 = 16;
/// `category + 24`: class method list (hostcall.c:375).
pub const CATEGORY_CLASS_ML_OFF: u64 = 24;
/// `objc_super + 8`: superclass (hostcall.c:1149).
pub const OBJC_SUPER_CLASS_OFF: u64 = 8;

/// Probe size for a chain node to count as a guest class
/// (`in_regions(k, 40)`, hostcall.c:441).
pub const CLASS_NODE_PROBE: u64 = 40;
/// Probe size for a `class_ro_t` (`in_regions(ro, 64)`, hostcall.c:443).
pub const CLASS_RO_PROBE: u64 = 64;
/// Probe size before reading `recv + 32` (`in_regions(recv, 64)`,
/// hostcall.c:1140).
pub const RECV_RO_PROBE: u64 = 64;
/// Probe size for a readable `cls` in category registration
/// (`in_regions(cls, 8)`, hostcall.c:374).
pub const CATEGORY_CLS_PROBE: u64 = 8;

/// Method-list header size: `w0` at `ml`, count at `ml + 4`
/// (hostcall.c:413). Entries start at `ml + 8`.
pub const METHOD_LIST_HEADER: u64 = 8;
/// Small-method-list entry size (hostcall.c:415-424).
pub const SMALL_METHOD_ENTSIZE: u32 = 12;
/// Minimum large-method-list entry size (hostcall.c:416); only the
/// first 24 bytes of an entry are ever probed or read.
pub const LARGE_METHOD_ENTSIZE_MIN: u32 = 24;
/// Small flag: `0x8000` in the high word of `w0`, i.e. bit 31
/// (`(w0 >> 16) & 0x8000`, hostcall.c:415).
pub const SMALL_METHOD_FLAG: u32 = 0x8000;
/// Method-count sanity cap, exclusive (hostcall.c:416).
pub const MAX_METHOD_COUNT: u32 = 100_000;
/// Superclass-chain hop cap (hostcall.c:440).
pub const MAX_CHAIN_HOPS: usize = 64;
/// Category registry cap, mirroring `g_gcats[4096]` (hostcall.c:370).
pub const MAX_GUEST_CATEGORIES: usize = 4096;
/// `GuestMethodInfo.types` capacity (hostcall.c:408).
pub const METHOD_TYPES_CAP: usize = 256;
/// Selector-match scratch buffer (hostcall.c:393).
pub const SEL_MATCH_BUF_CAP: usize = 512;
/// Receiver-classification name buffer (hostcall.c:1143).
pub const CLASS_NAME_BUF_CAP: usize = 256;

// ---------------------------------------------------------------------------
// Guest memory access: the two C primitives, behind a trait for tests
// ---------------------------------------------------------------------------

extern "C" {
    /// `memory.c:125`, `tl.h:53` — "is `[addr, addr+size)` inside one
    /// guest region?" (C `_Bool`; `bool` has the same repr, as in
    /// slice 54).
    fn in_regions(addr: u64, size: u64) -> bool;
    /// `memory.c:153`, `tl.h:54` — validated guest-memory read of
    /// `size` (1/2/4/8) bytes, little-endian into a `u64`.
    fn rd_mem(addr: u64, size: c_int) -> u64;
}

/// The guest-memory operations the C dispatch uses. Sizes match the C
/// probes exactly; `rd_mem` is only called after the corresponding
/// `in_regions` probe has passed, as at every C call site here.
pub trait GuestMemory {
    fn in_regions(&self, addr: u64, size: u64) -> bool;
    fn rd_mem(&self, addr: u64, size: u32) -> u64;
}

/// Binding to the C-owned `in_regions` / `rd_mem` (see TODOs).
pub struct HostGuestMemory;

impl GuestMemory for HostGuestMemory {
    fn in_regions(&self, addr: u64, size: u64) -> bool {
        // SAFETY: plain integer arguments, exactly as C calls it.
        unsafe { in_regions(addr, size) }
    }

    fn rd_mem(&self, addr: u64, size: u32) -> u64 {
        // SAFETY: sizes are the C constants 1/4/8 at the call sites.
        unsafe { rd_mem(addr, size as c_int) }
    }
}

// ---------------------------------------------------------------------------
// Guest string reads (hostcall.c:384-407)
// ---------------------------------------------------------------------------

/// Bytes of `buf` up to the first NUL (every buffer below is
/// NUL-terminated by construction, so this is the C string).
fn bytes_up_to_nul(buf: &[u8]) -> &[u8] {
    match buf.iter().position(|&b| b == 0) {
        Some(end) => &buf[..end],
        None => buf,
    }
}

/// Port of `guest_read_objc_str` (hostcall.c:384-390).
///
/// Returns `true` iff at least one printable byte was copied. The
/// pointer is rejected (buffer untouched) when null, out of regions,
/// or when the first byte is empty / non-printable; a non-printable
/// byte later truncates the copy. `buf[buf.len() - 1]` is forced to
/// NUL outside the early returns, so a string that fills the buffer
/// is truncated but still terminated (the C fix this preserves).
/// DEVIATION (guard only): an empty `buf` returns `false` instead of
/// the C's out-of-bounds `buf[bufsz - 1]` write; C callers pass
/// 64..=512 byte buffers.
pub fn guest_read_objc_str<M: GuestMemory>(mem: &M, ptr: u64, buf: &mut [u8]) -> bool {
    if ptr == 0 || !mem.in_regions(ptr, 1) {
        return false;
    }
    if buf.is_empty() {
        return false;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let c = mem.rd_mem(ptr.wrapping_add(i as u64), 1) as u8;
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
    buf[buf.len() - 1] = 0;
    i > 0
}

/// Port of `guest_read_cstr` (hostcall.c:401-407): copies bytes of
/// any value (type encodings are not printable-checked) until NUL,
/// buffer-full, or an invalid pointer — which leaves `buf` as the
/// empty string it was zeroed to. Final byte forced to NUL, as in C.
pub fn guest_read_cstr<M: GuestMemory>(mem: &M, ptr: u64, buf: &mut [u8]) {
    if buf.is_empty() {
        return;
    }
    buf[0] = 0;
    if ptr == 0 || !mem.in_regions(ptr, 1) {
        return;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let c = mem.rd_mem(ptr.wrapping_add(i as u64), 1) as u8;
        buf[i] = c;
        if c == 0 {
            break;
        }
        i += 1;
    }
    buf[buf.len() - 1] = 0;
}

/// Port of `guest_sel_matches` (hostcall.c:392-400) over raw bytes:
/// the name slot either points straight at the selector string or at
/// a `sel_t` whose first word points at it. The wanted name is
/// compared as a C string (up to its first NUL).
pub fn guest_sel_matches_bytes<M: GuestMemory>(mem: &M, slot: u64, want: &[u8]) -> bool {
    let want = bytes_up_to_nul(want);
    let mut buf = [0u8; SEL_MATCH_BUF_CAP];
    if guest_read_objc_str(mem, slot, &mut buf) && bytes_up_to_nul(&buf) == want {
        return true;
    }
    if mem.in_regions(slot, 8) {
        let v = mem.rd_mem(slot, 8);
        if v != 0
            && v != slot
            && mem.in_regions(v, 1)
            && guest_read_objc_str(mem, v, &mut buf)
            && bytes_up_to_nul(&buf) == want
        {
            return true;
        }
    }
    false
}

/// `&str` form of `guest_sel_matches_bytes`.
pub fn guest_sel_matches<M: GuestMemory>(mem: &M, slot: u64, want: &str) -> bool {
    guest_sel_matches_bytes(mem, slot, want.as_bytes())
}

// ---------------------------------------------------------------------------
// Method info and method-list scan (hostcall.c:408-435)
// ---------------------------------------------------------------------------

/// Port of `GuestMethodInfo` (hostcall.c:408): a guest IMP address
/// plus its type encoding, NUL-terminated within the fixed buffer.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestMethodInfo {
    pub imp: u64,
    pub types: [u8; METHOD_TYPES_CAP],
}

impl GuestMethodInfo {
    pub const fn new() -> Self {
        Self {
            imp: 0,
            types: [0; METHOD_TYPES_CAP],
        }
    }

    /// The type encoding as bytes, up to the terminating NUL.
    pub fn types_bytes(&self) -> &[u8] {
        bytes_up_to_nul(&self.types)
    }

    /// The type encoding as `&str`, or `None` if the guest bytes are
    /// not valid UTF-8 (encodings are ASCII in practice).
    pub fn types_str(&self) -> Option<&str> {
        std::str::from_utf8(self.types_bytes()).ok()
    }
}

impl Default for GuestMethodInfo {
    fn default() -> Self {
        Self::new()
    }
}

/// Sign-extended relative target of a small-method-list field:
/// `field_addr + (int32_t)rd_mem(field_addr, 4)` (hostcall.c:422-424).
fn rel32_target<M: GuestMemory>(mem: &M, field: u64) -> u64 {
    let off = mem.rd_mem(field, 4) as u32 as i32 as i64;
    field.wrapping_add(off as u64)
}

/// Port of `guest_scan_method_list` (hostcall.c:411-435). Linear scan
/// of one method list for `selname`; on a match fills `out` (IMP and
/// type encoding, read with `guest_read_cstr`, so a null types
/// pointer yields an empty encoding) and returns `true`. `out` is
/// untouched on every failure path, including a header rejected by
/// the count / entsize validation or an entry probe that breaks the
/// scan.
pub fn guest_scan_method_list<M: GuestMemory>(
    mem: &M,
    ml: u64,
    selname: &[u8],
    out: &mut GuestMethodInfo,
) -> bool {
    if ml == 0 || !mem.in_regions(ml, 8) {
        return false;
    }
    let w0 = mem.rd_mem(ml, 4) as u32;
    let cnt = mem.rd_mem(ml.wrapping_add(4), 4) as u32;
    let entsize = w0 & 0xFFFF;
    let is_small = (w0 >> 16) & SMALL_METHOD_FLAG != 0;
    if cnt >= MAX_METHOD_COUNT
        || (is_small && entsize != SMALL_METHOD_ENTSIZE)
        || (!is_small && entsize < LARGE_METHOD_ENTSIZE_MIN)
    {
        return false;
    }
    let stride = if is_small {
        SMALL_METHOD_ENTSIZE as u64
    } else {
        entsize as u64
    };
    let entry_probe = if is_small { 12 } else { 24 };
    for i in 0..cnt {
        let e = ml
            .wrapping_add(METHOD_LIST_HEADER)
            .wrapping_add((i as u64).wrapping_mul(stride));
        if !mem.in_regions(e, entry_probe) {
            break;
        }
        let (namep, typesp, imp) = if is_small {
            (
                rel32_target(mem, e),
                rel32_target(mem, e.wrapping_add(4)),
                rel32_target(mem, e.wrapping_add(8)),
            )
        } else {
            (
                mem.rd_mem(e, 8),
                mem.rd_mem(e.wrapping_add(8), 8),
                mem.rd_mem(e.wrapping_add(16), 8),
            )
        };
        if guest_sel_matches_bytes(mem, namep, selname) {
            out.imp = imp;
            guest_read_cstr(mem, typesp, &mut out.types);
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Categories (hostcall.c:369-379) and chain lookup (hostcall.c:438-462)
// ---------------------------------------------------------------------------

/// Port of `GuestCategory` (hostcall.c:369): one category's target
/// class and its instance / class method lists (either may be null).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestCategory {
    pub cls: u64,
    pub inst_ml: u64,
    pub class_ml: u64,
}

/// The category registry: the ported `guest_category_register`
/// (hostcall.c:371-379) over an owned entry list capped at
/// `MAX_GUEST_CATEGORIES`, deduplicated on the full triple.
#[derive(Clone, Debug, Default)]
pub struct GuestCategories {
    entries: Vec<GuestCategory>,
}

impl GuestCategories {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entries in registration order — the lookup scan order.
    pub fn as_slice(&self) -> &[GuestCategory] {
        &self.entries
    }

    /// Insert `cat` unless the registry is full or the exact triple
    /// is already present. Returns whether it was inserted (C returns
    /// nothing; the boolean only reports the outcome).
    pub fn register(&mut self, cat: GuestCategory) -> bool {
        if self.entries.len() >= MAX_GUEST_CATEGORIES {
            return false;
        }
        if self.entries.contains(&cat) {
            return false;
        }
        self.entries.push(cat);
        true
    }

    /// Port of `guest_category_register` (hostcall.c:371-379): read
    /// one guest `category` struct (`+8` cls, `+16` inst_ml, `+24`
    /// class_ml) and register it. Rejects a null struct, a full
    /// registry, a struct outside the guest regions (40-byte probe),
    /// and a null / out-of-region target class — in C's order, so a
    /// full registry returns before any field is read.
    pub fn register_guest_category<M: GuestMemory>(&mut self, mem: &M, cat: u64) -> bool {
        if cat == 0 || self.len() >= MAX_GUEST_CATEGORIES || !mem.in_regions(cat, 40) {
            return false;
        }
        let cls = mem.rd_mem(cat.wrapping_add(CATEGORY_CLS_OFF), 8);
        if cls == 0 || !mem.in_regions(cls, CATEGORY_CLS_PROBE) {
            return false;
        }
        let inst_ml = mem.rd_mem(cat.wrapping_add(CATEGORY_INST_ML_OFF), 8);
        let class_ml = mem.rd_mem(cat.wrapping_add(CATEGORY_CLASS_ML_OFF), 8);
        self.register(GuestCategory {
            cls,
            inst_ml,
            class_ml,
        })
    }
}

/// Process-global category mirror behind a mutex (see TODOs):
/// stands in for C's `g_gcats` / `g_ngcats`. A poisoned lock is
/// recovered with its contents rather than panicking the dispatch.
static G_GUEST_CATEGORIES: Mutex<GuestCategories> = Mutex::new(GuestCategories::new());

fn lock_guest_categories() -> MutexGuard<'static, GuestCategories> {
    match G_GUEST_CATEGORIES.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// `guest_category_register` (hostcall.c:371) against the global
/// registry and the C memory primitives.
pub fn guest_category_register(cat: u64) -> bool {
    lock_guest_categories().register_guest_category(&HostGuestMemory, cat)
}

/// Port of `guest_lookup_method2` (hostcall.c:438-458).
///
/// Walks from `start_node` (the class for instance methods, its
/// metaclass for class methods) up the superclass chain. Per node:
/// first the base method list (`ro` must pass the 64-byte probe),
/// then every category whose `cls` matches — the node itself for
/// instance methods, the parallel chain class `kc` for class
/// methods — in registration order. `kc` advances alongside only
/// while it is a guest node (`in_regions(kc, 40)`); otherwise it is
/// frozen, preserving C's stale-match behaviour.
///
/// Returns `true` with `out` filled on a match. On the
/// outside-regions node exit, `*host_super_out` (when given) receives
/// that node — the first host superclass — and `false` is returned;
/// exhausting the chain (null superclass) or the 64-hop cap leaves
/// `host_super_out` untouched, as in C.
pub fn guest_lookup_method2<M: GuestMemory>(
    mem: &M,
    cats: &[GuestCategory],
    start_node: u64,
    kc_class: u64,
    class_method: bool,
    selname: &[u8],
    out: &mut GuestMethodInfo,
    mut host_super_out: Option<&mut u64>,
) -> bool {
    let mut k = start_node;
    let mut kc = kc_class;
    for _hop in 0..MAX_CHAIN_HOPS {
        if k == 0 {
            break;
        }
        if !mem.in_regions(k, CLASS_NODE_PROBE) {
            if let Some(slot) = host_super_out.as_deref_mut() {
                *slot = k;
            }
            return false;
        }
        let ro = mem.rd_mem(k.wrapping_add(CLASS_RO_OFF), 8);
        if ro != 0 && mem.in_regions(ro, CLASS_RO_PROBE) {
            let ml = mem.rd_mem(ro.wrapping_add(RO_METHODS_OFF), 8);
            if guest_scan_method_list(mem, ml, selname, out) {
                return true;
            }
        }
        for cat in cats {
            let cml = if class_method {
                if cat.cls == kc {
                    cat.class_ml
                } else {
                    0
                }
            } else if cat.cls == k {
                cat.inst_ml
            } else {
                0
            };
            if cml != 0 && guest_scan_method_list(mem, cml, selname, out) {
                return true;
            }
        }
        let sup = mem.rd_mem(k.wrapping_add(CLASS_SUPER_OFF), 8);
        if kc != 0 && mem.in_regions(kc, CLASS_NODE_PROBE) {
            kc = mem.rd_mem(kc.wrapping_add(CLASS_SUPER_OFF), 8);
        }
        k = sup;
    }
    false
}

/// Port of the legacy `guest_lookup_method` wrapper
/// (hostcall.c:459-462): instance-method lookup starting at `start`,
/// with `start` doubling as the parallel chain class.
pub fn guest_lookup_method<M: GuestMemory>(
    mem: &M,
    cats: &[GuestCategory],
    start: u64,
    selname: &[u8],
    out: &mut GuestMethodInfo,
    host_super_out: Option<&mut u64>,
) -> bool {
    guest_lookup_method2(mem, cats, start, start, false, selname, out, host_super_out)
}

/// `guest_lookup_method2` against the global category registry and
/// the C memory primitives.
pub fn guest_lookup_method2_global(
    start_node: u64,
    kc_class: u64,
    class_method: bool,
    selname: &[u8],
    out: &mut GuestMethodInfo,
    host_super_out: Option<&mut u64>,
) -> bool {
    let cats = lock_guest_categories();
    guest_lookup_method2(
        &HostGuestMemory,
        cats.as_slice(),
        start_node,
        kc_class,
        class_method,
        selname,
        out,
        host_super_out,
    )
}

/// `guest_lookup_method` against the global registry (see above).
pub fn guest_lookup_method_global(
    start: u64,
    selname: &[u8],
    out: &mut GuestMethodInfo,
    host_super_out: Option<&mut u64>,
) -> bool {
    guest_lookup_method2_global(start, start, false, selname, out, host_super_out)
}

// ---------------------------------------------------------------------------
// Receiver classification and is_super start node (hostcall.c:1124-1153)
// ---------------------------------------------------------------------------

/// `is_stret` / `is_super` from the import name (hostcall.c:1124-1125):
/// plain substring tests (`_stret`, `Super`) over the C-string name,
/// so e.g. `objc_msgSendSuper2` also counts as super.
pub fn msg_send_name_flags(name: &[u8]) -> (bool, bool) {
    let name = bytes_up_to_nul(name);
    (
        contains_subslice(name, b"_stret"),
        contains_subslice(name, b"Super"),
    )
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Receiver resolution at dispatch entry (hostcall.c:1127): for a
/// super send, `arg0` is an `objc_super*` and the receiver is its
/// `self` field; otherwise `arg0` already is the receiver.
pub fn guest_msg_recv<M: GuestMemory>(mem: &M, arg0: u64, is_super: bool) -> u64 {
    if is_super {
        mem.rd_mem(arg0, 8)
    } else {
        arg0
    }
}

/// The guest-dispatch facts for one send, as computed at
/// hostcall.c:1136-1152.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestReceiver {
    /// `rd_mem(recv, 8)` — the receiver's class or metaclass.
    pub isa: u64,
    /// `recv` itself looks like a class (ro + name heuristic).
    pub recv_is_class: bool,
    /// Non-meta class for category matching / `class` answers;
    /// see the `is_super` overwrite quirk in `classify_guest_receiver`.
    pub klass: u64,
    /// First chain node for `guest_lookup_method2`.
    pub start_node: u64,
}

/// The `recv_is_class` heuristic (hostcall.c:1140-1145): the receiver
/// must be readable for 64 bytes, its `+32` word must be a readable
/// `class_ro_t` (64-byte probe), and that ro's name must read as a
/// printable ObjC string. Instances normally fail (their `+32` word
/// is ivar bytes, not an ro); anything passing is treated as a class.
/// Distinct from the host-side `tl_recv_is_class` (hostcall.c:281),
/// which asks the live host runtime whether the receiver is a
/// metaclass — that check is not ported here (see TODOs).
pub fn guest_recv_is_class<M: GuestMemory>(mem: &M, recv: u64) -> bool {
    if !mem.in_regions(recv, RECV_RO_PROBE) {
        return false;
    }
    let recv_ro = mem.rd_mem(recv.wrapping_add(CLASS_RO_OFF), 8);
    if recv_ro == 0 || !mem.in_regions(recv_ro, CLASS_RO_PROBE) {
        return false;
    }
    let namep = mem.rd_mem(recv_ro.wrapping_add(RO_NAME_OFF), 8);
    let mut nmbuf = [0u8; CLASS_NAME_BUF_CAP];
    guest_read_objc_str(mem, namep, &mut nmbuf)
}

/// Port of the guest-entry classification (hostcall.c:1136-1152):
/// `klass` / `start_node` for an already-resolved `recv` (see
/// `guest_msg_recv`); `objc_super` is the original `arg0` and is only
/// read when `is_super`.
///
/// Returns `None` when the C code would not take the guest path at
/// all: a nil receiver (answered directly at hostcall.c:1134) or
/// `isa` not in the guest regions (host dispatch, hostcall.c:1138).
///
/// `is_super` handling, verbatim: the superclass comes from
/// `objc_super + 8`; for a class receiver the start node is that
/// superclass's isa (its metaclass) when the superclass is a guest
/// class, else the superclass pointer itself; then `klass` is
/// replaced by the start node whenever the start node is readable
/// and `*start_node != 0` — so for class receivers `klass` becomes
/// the superclass's metaclass. Preserved, not fixed.
pub fn classify_guest_receiver<M: GuestMemory>(
    mem: &M,
    recv: u64,
    is_super: bool,
    objc_super: u64,
) -> Option<GuestReceiver> {
    if recv == 0 {
        return None;
    }
    let isa = mem.rd_mem(recv.wrapping_add(CLASS_ISA_OFF), 8);
    if !mem.in_regions(isa, 1) {
        return None;
    }
    let recv_is_class = guest_recv_is_class(mem, recv);
    let mut klass = if recv_is_class { recv } else { isa };
    let start_node = if is_super {
        let sup = mem.rd_mem(objc_super.wrapping_add(OBJC_SUPER_CLASS_OFF), 8);
        let start = if recv_is_class {
            if mem.in_regions(sup, 8) {
                mem.rd_mem(sup, 8)
            } else {
                sup
            }
        } else {
            sup
        };
        if mem.in_regions(start, 8) && mem.rd_mem(start, 8) != 0 {
            klass = start;
        }
        start
    } else if recv_is_class {
        isa
    } else {
        klass
    };
    Some(GuestReceiver {
        isa,
        recv_is_class,
        klass,
        start_node,
    })
}

/// `classify_guest_receiver` with the receiver resolved from `arg0`
/// in one step (hostcall.c:1127 then the classification above).
pub fn classify_guest_msg_receiver<M: GuestMemory>(
    mem: &M,
    arg0: u64,
    is_super: bool,
) -> Option<GuestReceiver> {
    let recv = guest_msg_recv(mem, arg0, is_super);
    classify_guest_receiver(mem, recv, is_super, arg0)
}

// ---------------------------------------------------------------------------
// Tests: core logic over a fake guest memory (one mapped region).
// The HostGuestMemory / global wrappers are exercised only at
// integration, where the C memory primitives exist.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct FakeMem {
        regions: Vec<(u64, u64)>,
        bytes: BTreeMap<u64, u8>,
    }

    impl FakeMem {
        fn new() -> Self {
            Self {
                regions: Vec::new(),
                bytes: BTreeMap::new(),
            }
        }

        fn add_region(&mut self, lo: u64, hi: u64) {
            self.regions.push((lo, hi));
        }

        fn put(&mut self, addr: u64, data: &[u8]) {
            for (i, b) in data.iter().enumerate() {
                self.bytes.insert(addr.wrapping_add(i as u64), *b);
            }
        }

        fn put_u32(&mut self, addr: u64, v: u32) {
            self.put(addr, &v.to_le_bytes());
        }

        fn put_u64(&mut self, addr: u64, v: u64) {
            self.put(addr, &v.to_le_bytes());
        }

        fn put_cstr(&mut self, addr: u64, s: &[u8]) {
            self.put(addr, s);
            self.bytes.insert(addr.wrapping_add(s.len() as u64), 0);
        }
    }

    impl GuestMemory for FakeMem {
        fn in_regions(&self, addr: u64, size: u64) -> bool {
            let end = addr.wrapping_add(size);
            self.regions
                .iter()
                .any(|&(lo, hi)| addr >= lo && end >= addr && end <= hi)
        }

        fn rd_mem(&self, addr: u64, size: u32) -> u64 {
            let mut v = 0u64;
            for i in 0..size {
                if let Some(b) = self.bytes.get(&addr.wrapping_add(i as u64)) {
                    v |= (*b as u64) << (8 * i);
                }
            }
            v
        }
    }

    /// One big guest region, `0x1000..0x20000`; host pointers used in
    /// the tests (e.g. `0xDEAD_0000`) fall outside it.
    fn guest_mem() -> FakeMem {
        let mut m = FakeMem::new();
        m.add_region(0x1000, 0x20000);
        m
    }

    fn put_class_node(mem: &mut FakeMem, node: u64, isa: u64, sup: u64, ro: u64) {
        mem.put_u64(node, isa);
        mem.put_u64(node + 8, sup);
        mem.put_u64(node + 32, ro);
    }

    fn put_ro(mem: &mut FakeMem, ro: u64, namep: u64, ml: u64) {
        mem.put_u64(ro + 24, namep);
        mem.put_u64(ro + 32, ml);
    }

    fn put_large_method_list(mem: &mut FakeMem, ml: u64, entries: &[(u64, u64, u64)]) {
        mem.put_u32(ml, LARGE_METHOD_ENTSIZE_MIN);
        mem.put_u32(ml + 4, entries.len() as u32);
        for (i, &(namep, typesp, imp)) in entries.iter().enumerate() {
            let e = ml + 8 + i as u64 * 24;
            mem.put_u64(e, namep);
            mem.put_u64(e + 8, typesp);
            mem.put_u64(e + 16, imp);
        }
    }

    fn put_small_method_list(mem: &mut FakeMem, ml: u64, entries: &[(u64, u64, u64)]) {
        mem.put_u32(ml, (SMALL_METHOD_FLAG << 16) | SMALL_METHOD_ENTSIZE);
        mem.put_u32(ml + 4, entries.len() as u32);
        for (i, &(namep, typesp, imp)) in entries.iter().enumerate() {
            let e = ml + 8 + i as u64 * 12;
            mem.put_u32(e, namep.wrapping_sub(e) as u32);
            mem.put_u32(e + 4, typesp.wrapping_sub(e + 4) as u32);
            mem.put_u32(e + 8, imp.wrapping_sub(e + 8) as u32);
        }
    }

    #[test]
    fn objc_str_reads_printable_and_truncates_at_nonprintable() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"hello");
        mem.put_cstr(0x5100, b"ab\x07cd");
        mem.put(0x5200, b"a\x80b\0");

        let mut buf = [0xEEu8; 16];
        assert!(guest_read_objc_str(&mem, 0x5000, &mut buf));
        assert_eq!(bytes_up_to_nul(&buf), b"hello");
        assert_eq!(buf[5], 0);

        // Non-printable after output: truncated success.
        let mut buf = [0xEEu8; 16];
        assert!(guest_read_objc_str(&mem, 0x5100, &mut buf));
        assert_eq!(bytes_up_to_nul(&buf), b"ab");
        assert_eq!(buf[2], 0);

        // Byte >= 0x80 is non-printable here, as C's signed char compares.
        let mut buf = [0xEEu8; 16];
        assert!(guest_read_objc_str(&mem, 0x5200, &mut buf));
        assert_eq!(bytes_up_to_nul(&buf), b"a");

        // Empty string and nil / out-of-region pointers fail.
        mem.put_cstr(0x5300, b"");
        let mut buf = [0xEEu8; 16];
        assert!(!guest_read_objc_str(&mem, 0x5300, &mut buf));
        assert!(!guest_read_objc_str(&mem, 0, &mut buf));
        assert!(!guest_read_objc_str(&mem, 0xDEAD_0000, &mut buf));
    }

    #[test]
    fn objc_str_early_failures_leave_buffer_untouched() {
        let mut mem = guest_mem();
        mem.put(0x5000, b"\x07rest\0"); // non-printable first byte
        let mut buf = [0xEEu8; 8];
        assert!(!guest_read_objc_str(&mem, 0x5000, &mut buf));
        assert_eq!(buf, [0xEEu8; 8]);
        assert!(!guest_read_objc_str(&mem, 0, &mut buf));
        assert_eq!(buf, [0xEEu8; 8]);
    }

    #[test]
    fn objc_str_forces_final_nul_on_truncation() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"abcdef");
        // Buffer holds at most bufsz-1 chars; the last byte is forced
        // to NUL and the truncated read still succeeds (i > 0).
        let mut buf = [0xEEu8; 4];
        assert!(guest_read_objc_str(&mem, 0x5000, &mut buf));
        assert_eq!(buf, [b'a', b'b', b'c', 0]);
        // A 1-byte buffer can hold only the terminator: failure.
        let mut tiny = [0xEEu8; 1];
        assert!(!guest_read_objc_str(&mem, 0x5000, &mut tiny));
        assert_eq!(tiny, [0]);
    }

    #[test]
    fn read_cstr_preserves_bytes_and_forces_final_nul() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"v@:i");
        mem.put(0x5100, b"\x01\xffx\0");

        let mut buf = [0xEEu8; 16];
        guest_read_cstr(&mem, 0x5000, &mut buf);
        assert_eq!(bytes_up_to_nul(&buf), b"v@:i");

        // No printable check, unlike guest_read_objc_str.
        let mut buf = [0xEEu8; 16];
        guest_read_cstr(&mem, 0x5100, &mut buf);
        assert_eq!(bytes_up_to_nul(&buf), &[0x01u8, 0xFF, b'x']);

        // Invalid pointer: the initial buf[0] = 0 stands, rest kept.
        let mut buf = [b'Z'; 8];
        guest_read_cstr(&mem, 0, &mut buf);
        assert_eq!(buf[0], 0);
        assert_eq!(&buf[1..], b"ZZZZZZZ");

        // Truncation: final byte forced to NUL.
        let mut buf = [0xEEu8; 4];
        guest_read_cstr(&mem, 0x5000, &mut buf);
        assert_eq!(buf, [b'v', b'@', b':', 0]);
    }

    #[test]
    fn sel_matches_direct_sel_t_and_guards() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"doIt");
        mem.put_u64(0x5100, 0x5200); // sel_t { name }
        mem.put_cstr(0x5200, b"doIt");
        mem.put_u64(0x5300, 0x5300); // sel_t pointing at itself

        assert!(guest_sel_matches(&mem, 0x5000, "doIt"));
        assert!(guest_sel_matches_bytes(&mem, 0x5000, b"doIt\0trailing"));
        assert!(guest_sel_matches(&mem, 0x5100, "doIt"));
        assert!(!guest_sel_matches(&mem, 0x5000, "other"));
        assert!(!guest_sel_matches(&mem, 0x5300, "doIt"));
        assert!(!guest_sel_matches(&mem, 0, "doIt"));
    }

    #[test]
    fn scan_large_method_list() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"selA");
        mem.put_cstr(0x5100, b"v@:");
        mem.put_cstr(0x5200, b"selB");
        put_large_method_list(
            &mut mem,
            0x6000,
            &[(0x5000, 0x5100, 0xA001), (0x5200, 0, 0xA002)],
        );

        let mut out = GuestMethodInfo {
            imp: 0xDEAD,
            types: [7; METHOD_TYPES_CAP],
        };
        assert!(guest_scan_method_list(&mem, 0x6000, b"selB", &mut out));
        assert_eq!(out.imp, 0xA002);
        // Null types pointer -> empty encoding, written on match.
        assert_eq!(out.types_bytes(), b"");

        let mut out = GuestMethodInfo {
            imp: 0xDEAD,
            types: [7; METHOD_TYPES_CAP],
        };
        assert!(!guest_scan_method_list(&mem, 0x6000, b"missing", &mut out));
        assert_eq!(out.imp, 0xDEAD);
        assert_eq!(out.types[0], 7);
    }

    #[test]
    fn scan_small_relative_method_list() {
        let mut mem = guest_mem();
        mem.put_cstr(0x7000, b"smallA");
        mem.put_cstr(0x7100, b"v@:");
        mem.put_cstr(0x5F00, b"smallB"); // before the list: negative rel32
        mem.put_cstr(0x5F80, b"i@:");
        put_small_method_list(
            &mut mem,
            0x6000,
            &[(0x7000, 0x7100, 0xA101), (0x5F00, 0x5F80, 0xA102 as u64)],
        );

        let mut out = GuestMethodInfo::new();
        assert!(guest_scan_method_list(&mem, 0x6000, b"smallA", &mut out));
        assert_eq!(out.imp, 0xA101);
        assert_eq!(out.types_str(), Some("v@:"));

        let mut out = GuestMethodInfo::new();
        assert!(guest_scan_method_list(&mem, 0x6000, b"smallB", &mut out));
        assert_eq!(out.imp, 0xA102);
        assert_eq!(out.types_str(), Some("i@:"));
    }

    #[test]
    fn scan_rejects_bad_headers_and_stops_at_region_end() {
        let mut mem = guest_mem();
        let mut out = GuestMethodInfo::new();

        // Null list, huge count, bad entsizes all reject up front.
        assert!(!guest_scan_method_list(&mem, 0, b"x", &mut out));
        mem.put_u32(0x6000, 24);
        mem.put_u32(0x6004, MAX_METHOD_COUNT);
        assert!(!guest_scan_method_list(&mem, 0x6000, b"x", &mut out));
        mem.put_u32(0x6000, (SMALL_METHOD_FLAG << 16) | 16); // small, es != 12
        mem.put_u32(0x6004, 1);
        assert!(!guest_scan_method_list(&mem, 0x6000, b"x", &mut out));
        mem.put_u32(0x6000, 16); // large, es < 24
        assert!(!guest_scan_method_list(&mem, 0x6000, b"x", &mut out));

        // Header near the region end: first entry probe (24 bytes)
        // fails, scan breaks with no match and out untouched.
        mem.put_u32(0x1FFF0, 24);
        mem.put_u32(0x1FFF4, 4);
        out.imp = 0xDEAD;
        assert!(!guest_scan_method_list(&mem, 0x1FFF0, b"x", &mut out));
        assert_eq!(out.imp, 0xDEAD);
    }

    #[test]
    fn lookup_walks_superclass_chain() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"Sub");
        mem.put_cstr(0x5100, b"Super");
        mem.put_cstr(0x5200, b"superMethod");
        mem.put_cstr(0x5300, b"i@:");
        // Sub (0x3000) -> Super (0x3800) -> null.
        put_ro(&mut mem, 0x3100, 0x5000, 0);
        put_class_node(&mut mem, 0x3000, 0x3400, 0x3800, 0x3100);
        put_ro(&mut mem, 0x3900, 0x5100, 0x6000);
        put_class_node(&mut mem, 0x3800, 0x3C00, 0, 0x3900);
        put_large_method_list(&mut mem, 0x6000, &[(0x5200, 0x5300, 0xBEEF)]);

        let mut out = GuestMethodInfo::new();
        assert!(guest_lookup_method2(
            &mem,
            &[],
            0x3000,
            0x3000,
            false,
            b"superMethod",
            &mut out,
            None,
        ));
        assert_eq!(out.imp, 0xBEEF);
        assert_eq!(out.types_str(), Some("i@:"));

        // Legacy wrapper: same walk, start doubles as kc.
        let mut out = GuestMethodInfo::new();
        assert!(guest_lookup_method(&mem, &[], 0x3000, b"superMethod", &mut out, None));

        let mut out = GuestMethodInfo::new();
        assert!(!guest_lookup_method(&mem, &[], 0x3000, b"missing", &mut out, None));
    }

    #[test]
    fn lookup_categories_and_parallel_kc_chain() {
        let mut mem = guest_mem();
        // Class side: start node is the metaclass M0, kc starts at C0.
        // M0 -> M1 (super metaclass); C0 -> C1 (superclass). No base lists.
        put_class_node(&mut mem, 0x3400, 0x4800, 0x3C00, 0); // M0
        put_class_node(&mut mem, 0x3C00, 0x4800, 0, 0); // M1
        put_class_node(&mut mem, 0x3000, 0x3400, 0x3800, 0); // C0
        put_class_node(&mut mem, 0x3800, 0x3C00, 0, 0); // C1
        mem.put_cstr(0x5000, b"classOnly");
        mem.put_cstr(0x5100, b"instOnly");
        mem.put_cstr(0x5200, b"superClassOnly");
        put_large_method_list(&mut mem, 0x6000, &[(0x5000, 0, 0xC001)]);
        put_large_method_list(&mut mem, 0x6100, &[(0x5100, 0, 0xC002)]);
        put_large_method_list(&mut mem, 0x6200, &[(0x5200, 0, 0xC003)]);
        let cats = [
            GuestCategory {
                cls: 0x3000,
                inst_ml: 0x6100,
                class_ml: 0x6000,
            },
            GuestCategory {
                cls: 0x3800,
                inst_ml: 0,
                class_ml: 0x6200,
            },
        ];

        let mut out = GuestMethodInfo::new();
        // Class method on C0's category: matches via kc == C0.
        assert!(guest_lookup_method2(
            &mem, &cats, 0x3400, 0x3000, true, b"classOnly", &mut out, None,
        ));
        assert_eq!(out.imp, 0xC001);
        // The inst_ml side is not consulted for class methods.
        assert!(!guest_lookup_method2(
            &mem, &cats, 0x3400, 0x3000, true, b"instOnly", &mut out, None,
        ));
        // Found on the second hop only if kc advanced C0 -> C1 in
        // parallel with M0 -> M1.
        assert!(guest_lookup_method2(
            &mem, &cats, 0x3400, 0x3000, true, b"superClassOnly", &mut out, None,
        ));
        assert_eq!(out.imp, 0xC003);
        // Instance side: inst_ml of the node itself is consulted.
        assert!(guest_lookup_method2(
            &mem, &cats, 0x3000, 0x3000, false, b"instOnly", &mut out, None,
        ));
        assert_eq!(out.imp, 0xC002);
        assert!(!guest_lookup_method2(
            &mem, &cats, 0x3000, 0x3000, false, b"superClassOnly", &mut out, None,
        ));
    }

    #[test]
    fn lookup_host_super_only_on_outside_regions_exit() {
        let mut mem = guest_mem();
        // Sub -> host superclass (outside the fake region).
        put_class_node(&mut mem, 0x3000, 0x3400, 0xDEAD_0000, 0);

        let mut out = GuestMethodInfo {
            imp: 0xDEAD,
            types: [0; METHOD_TYPES_CAP],
        };
        let mut host_super = 0x1234u64;
        assert!(!guest_lookup_method2(
            &mem,
            &[],
            0x3000,
            0x3000,
            false,
            b"missing",
            &mut out,
            Some(&mut host_super),
        ));
        assert_eq!(host_super, 0xDEAD_0000);
        assert_eq!(out.imp, 0xDEAD);

        // Chain ending in a null superclass leaves host_super untouched.
        put_class_node(&mut mem, 0x3800, 0x3C00, 0, 0);
        let mut host_super = 0x1234u64;
        assert!(!guest_lookup_method2(
            &mem,
            &[],
            0x3800,
            0x3800,
            false,
            b"missing",
            &mut out,
            Some(&mut host_super),
        ));
        assert_eq!(host_super, 0x1234);
    }

    #[test]
    fn lookup_respects_64_hop_cap() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"at63");
        mem.put_cstr(0x5100, b"deep");
        put_large_method_list(&mut mem, 0x7000, &[(0x5000, 0, 0xD063)]);
        put_large_method_list(&mut mem, 0x7100, &[(0x5100, 0, 0xD069)]);
        // 70 linked nodes; only hop 63 and hop 69 carry methods.
        for i in 0..70u64 {
            let node = 0x10000 + i * 0x40;
            let sup = if i + 1 < 70 { node + 0x40 } else { 0 };
            let ro = match i {
                63 => 0x18000,
                69 => 0x18100,
                _ => 0,
            };
            put_class_node(&mut mem, node, 0x3400, sup, ro);
        }
        put_ro(&mut mem, 0x18000, 0x5000, 0x7000);
        put_ro(&mut mem, 0x18100, 0x5100, 0x7100);

        let mut out = GuestMethodInfo::new();
        assert!(guest_lookup_method(&mem, &[], 0x10000, b"at63", &mut out, None));
        assert_eq!(out.imp, 0xD063);
        // Hop 69 is past the cap: not found.
        assert!(!guest_lookup_method(&mem, &[], 0x10000, b"deep", &mut out, None));
    }

    #[test]
    fn category_register_dedup_guards_and_cap() {
        let mut mem = guest_mem();
        // Guest category struct at 0x5000 for cls 0x3000.
        mem.put_u64(0x5000 + CATEGORY_CLS_OFF, 0x3000);
        mem.put_u64(0x5000 + CATEGORY_INST_ML_OFF, 0x6000);
        mem.put_u64(0x5000 + CATEGORY_CLASS_ML_OFF, 0x6800);
        // Struct with a null cls must be rejected.
        mem.put_u64(0x5100 + CATEGORY_CLS_OFF, 0);

        let mut cats = GuestCategories::new();
        assert!(cats.register_guest_category(&mem, 0x5000));
        assert!(!cats.register_guest_category(&mem, 0x5000)); // dedup
        assert!(!cats.register_guest_category(&mem, 0x5100)); // null cls
        assert!(!cats.register_guest_category(&mem, 0)); // null struct
        assert!(!cats.register_guest_category(&mem, 0xDEAD_0000)); // outside
        assert_eq!(cats.len(), 1);
        assert_eq!(
            cats.as_slice()[0],
            GuestCategory {
                cls: 0x3000,
                inst_ml: 0x6000,
                class_ml: 0x6800,
            }
        );

        // Cap: a full registry refuses new triples (checked before reads).
        let mut full = GuestCategories::new();
        for i in 0..MAX_GUEST_CATEGORIES as u64 {
            assert!(full.register(GuestCategory {
                cls: 0x1000 + i,
                inst_ml: 0,
                class_ml: 0,
            }));
        }
        assert!(!full.register(GuestCategory {
            cls: 0x9999,
            inst_ml: 0,
            class_ml: 0,
        }));
        assert!(!full.register_guest_category(&mem, 0x5000));
    }

    #[test]
    fn receiver_classification_instance_vs_class() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"Foo");
        // Class C at 0x3000: isa = metaclass M (0x3400), ro with name.
        put_ro(&mut mem, 0x3100, 0x5000, 0);
        put_class_node(&mut mem, 0x3000, 0x3400, 0, 0x3100);
        put_class_node(&mut mem, 0x3400, 0x4800, 0, 0); // M, isa = root meta
        // Instance object at 0x8000: isa = C, +32 word is 0 (no ro).
        mem.put_u64(0x8000, 0x3000);

        let class_recv = classify_guest_receiver(&mem, 0x3000, false, 0).unwrap();
        assert_eq!(
            class_recv,
            GuestReceiver {
                isa: 0x3400,
                recv_is_class: true,
                klass: 0x3000,
                start_node: 0x3400,
            }
        );

        let inst_recv = classify_guest_receiver(&mem, 0x8000, false, 0).unwrap();
        assert_eq!(
            inst_recv,
            GuestReceiver {
                isa: 0x3000,
                recv_is_class: false,
                klass: 0x3000,
                start_node: 0x3000,
            }
        );
        assert!(guest_recv_is_class(&mem, 0x3000));
        assert!(!guest_recv_is_class(&mem, 0x8000));
    }

    #[test]
    fn receiver_is_super_instance() {
        let mut mem = guest_mem();
        // Superclass SC (isa SM != 0); instance of C; objc_super {obj, SC}.
        put_class_node(&mut mem, 0x3800, 0x3C00, 0, 0);
        mem.put_u64(0x8000, 0x3000);
        mem.put_u64(0x9000, 0x8000);
        mem.put_u64(0x9000 + OBJC_SUPER_CLASS_OFF, 0x3800);

        assert_eq!(guest_msg_recv(&mem, 0x9000, true), 0x8000);
        let recv = classify_guest_msg_receiver(&mem, 0x9000, true).unwrap();
        assert!(!recv.recv_is_class);
        assert_eq!(recv.start_node, 0x3800);
        // *start_node (SC's isa) is readable and non-null: klass = SC.
        assert_eq!(recv.klass, 0x3800);
    }

    #[test]
    fn receiver_is_super_class_goes_through_metaclass() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"Foo");
        put_ro(&mut mem, 0x3100, 0x5000, 0);
        // C -> M; SC -> SM; both metaclasses have a root-meta isa.
        put_class_node(&mut mem, 0x3000, 0x3400, 0x3800, 0x3100);
        put_class_node(&mut mem, 0x3800, 0x3C00, 0, 0x3900);
        mem.put_u64(0x3C00, 0x4800);
        // objc_super { C, SC } at 0x9000.
        mem.put_u64(0x9000, 0x3000);
        mem.put_u64(0x9000 + OBJC_SUPER_CLASS_OFF, 0x3800);

        let recv = classify_guest_receiver(&mem, 0x3000, true, 0x9000).unwrap();
        assert!(recv.recv_is_class);
        // Start node is the superclass's metaclass...
        assert_eq!(recv.start_node, 0x3C00);
        // ...and the C quirk overwrites klass with it too, because
        // *start_node (root meta) is readable and non-null.
        assert_eq!(recv.klass, 0x3C00);
    }

    #[test]
    fn receiver_is_super_class_with_host_superclass() {
        let mut mem = guest_mem();
        mem.put_cstr(0x5000, b"Foo");
        put_ro(&mut mem, 0x3100, 0x5000, 0);
        put_class_node(&mut mem, 0x3000, 0x3400, 0, 0x3100);
        // objc_super { C, host_class } — host_class is outside regions.
        mem.put_u64(0x9000, 0x3000);
        mem.put_u64(0x9000 + OBJC_SUPER_CLASS_OFF, 0xDEAD_0000);

        let recv = classify_guest_receiver(&mem, 0x3000, true, 0x9000).unwrap();
        assert!(recv.recv_is_class);
        // No guest metaclass to step to: start at the host pointer,
        // and klass keeps its pre-super value (the receiver class).
        assert_eq!(recv.start_node, 0xDEAD_0000);
        assert_eq!(recv.klass, 0x3000);
    }

    #[test]
    fn receiver_none_for_nil_or_non_guest_isa() {
        let mut mem = guest_mem();
        // Object whose isa is a host (non-guest) pointer: host path.
        mem.put_u64(0x8000, 0xDEAD_0000);
        assert!(classify_guest_receiver(&mem, 0x8000, false, 0).is_none());
        // Nil receiver: answered by the caller, never classified.
        assert!(classify_guest_receiver(&mem, 0, false, 0).is_none());
    }

    #[test]
    fn msg_send_name_flags_are_substring_tests() {
        assert_eq!(msg_send_name_flags(b"objc_msgSend"), (false, false));
        assert_eq!(msg_send_name_flags(b"objc_msgSendSuper"), (false, true));
        assert_eq!(msg_send_name_flags(b"objc_msgSendSuper_stret"), (true, true));
        assert_eq!(msg_send_name_flags(b"objc_msgSend_stret"), (true, false));
        // strstr semantics: substring anywhere, case-sensitive.
        assert_eq!(msg_send_name_flags(b"objc_msgSendSuper2"), (false, true));
        assert_eq!(msg_send_name_flags(b"objc_msgSendSuper\0_stret"), (false, true));
    }
}
