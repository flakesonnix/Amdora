//! Slice 70 — TLS bootstrap: per-image descriptor scan, lazy
//! `_tlv_bootstrap`, thread-exit destructor registration/drain, and the
//! lazily allocated TCB pointer behind `MRS TPIDR_EL0`.
//!
//! C sources ported:
//! - `src/loader.c:354-382` — `scan_tlv_image`: first pass over the
//!   current image's sections collects the TLS template
//!   (`__thread_data` address/size, `__thread_bss` size appended,
//!   `__thread_init` function list copied out); second pass creates one
//!   `TlvDesc` record per `__thread_vars` descriptor, stamping each
//!   descriptor's key field (`desc + 8`).
//! - `src/tl.h:100-102` — `TlvDesc` layout and the `g_tlv[]` / `g_ntlv` /
//!   `g_tlv_key_counter` / `g_tlv_image_counter` declarations (storage is
//!   `src/hostcall.c:29`; see TODOs).
//! - `src/hostcall.c:1439-1465` — `tlv_blocks` (thread-local block table)
//!   and `tl_tlv_bootstrap_impl`: find the record by descriptor address,
//!   grow the per-thread table to the image id, read the guest offset
//!   from `desc + 16`, return the cached block on a hit, otherwise
//!   `mmap` (or `calloc` on failure) + register + copy the template +
//!   publish + run the image's init functions, and return `blk + off`.
//! - `src/hostcall.c:27` — `tl_tlv_bootstrap_host`, the plain
//!   `void *(*)(void *)` handed out by `resolve_symbol`
//!   (`hostcall.c:75-78`) for `_tlv_bootstrap` / `tlv_bootstrap` imports;
//!   `hostcall.c:1729-1732` is the interpreter-side dispatch of the same
//!   import (`x0 = impl(x0)`, `pc = strip_pac(x30)` — see TODOs).
//! - `src/hostcall.c:1466-1474` — `TlvDtor`, `tls_tlv_dtors`, and
//!   `drain_tlv_dtors`; `src/hostcall.c:1733-1739` — the
//!   `__tlv_atexit` / `_tlv_atexit` / `__cxa_thread_atexit` /
//!   `_cxa_thread_atexit` registration inside `host_call_dispatch`
//!   (`fn = x0`, `arg = x1`, result `x0 = 0`). Drain is called at main
//!   exit (`src/main.c:190`) and at guest thread exit
//!   (`hostcall.c:2209`, `guest_thread_entry`).
//! - `src/hostcall.c:30` — `_Thread_local unsigned char *tl_tcb_ptr`
//!   definition (`src/tl.h:63` declaration), allocated lazily at
//!   `src/interp.c:116` (`if (!tl_tcb_ptr) tl_tcb_ptr = calloc(1, 4096)`,
//!   value returned by `MRS Xt, TPIDR_EL0`). Slice 54 already ports the
//!   MRS side; the lazy-allocation core is reproduced here per the
//!   slice assignment and must be deduplicated (see TODOs).
//! - Helpers referenced, called as C: `rd_mem`/`wr_mem`
//!   (`src/tl.h:54-55`), `add_region` (`tl.h:51`), `run_guest_fn2`
//!   (`tl.h:89`; `run_guest_handler(fn, arg)` wraps it as
//!   `run_guest_fn2(fn, arg, 0)`, `hostcall.c:1417`), `g_trace_imports`,
//!   and the loader globals `g_sections`/`g_nsections`/`g_slide`
//!   (`tl.h:109,113-114`).
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - One template and one block per *image*, not per variable. Every
//!   `__thread_vars` entry of an image shares the image's
//!   `template_addr`/`template_size`/`init_funcs`; variables differ only
//!   by the guest offset stored at `desc + 16`, which `_tlv_bootstrap`
//!   adds to the block base on every call.
//! - Template size is `__thread_data` size *plus* `__thread_bss` size
//!   (order-dependent accumulation across the section scan, exactly as
//!   in C), while the copy source is only `__thread_data`'s rebased
//!   address: the anonymous block is zero-filled, so the bss tail and
//!   any unwritten remainder stay zero. The copy happens only when
//!   both `template_addr` and `template_size` are non-zero, and copies
//!   `min(template_size, sz)` bytes where `sz` is the (fallback-64)
//!   allocation size.
//! - `__thread_init` is `malloc`-copied at scan time (a snapshot of the
//!   function addresses, `size / 8` entries, truncating a trailing
//!   partial word). The same pointer is stored in every record of the
//!   image and never freed. A repeated `__thread_init` section
//!   overwrites the pointer (leaking the earlier copy) and, when its
//!   count is 0, leaves the pointer in place with `n_init_funcs == 0`.
//! - Scan side effects happen even for images with no `__thread_vars`:
//!   `g_tlv_image_counter` advances once per scan, and no key is
//!   consumed. Keys start at 1 (`++g_tlv_key_counter`, shared across
//!   images) and are written to guest memory at `desc + 8` via
//!   `wr_mem` *before* `g_ntlv` advances; scanning stops at the fixed
//!   8192-record table (`g_ntlv < 8192` re-checked per descriptor).
//! - Publish-before-init: the fresh block is stored in
//!   `tlv_blocks[img]` *before* any init function runs, and only then
//!   are the init functions called in order with `(blk, 0)` (block
//!   base, not `blk + off`). An init function that re-enters
//!   `_tlv_bootstrap` for the same image therefore hits the cache and
//!   returns the same `blk + off` instead of re-allocating or recursing.
//!   In Rust this also means no `RefCell` borrow is held across
//!   `run_guest_fn2` anywhere below: re-entrant bootstrap and
//!   `__tlv_atexit` registration from guest init/destructor code take
//!   the thread-local tables again.
//! - Cache-hit path still grows the table first and reads the offset
//!   from guest memory (`rd_mem(desc + 16, 8)`) before checking the
//!   slot, so a guest-patched offset is honoured on every call.
//! - Allocation: `sz = template_size ? template_size : 64`,
//!   `mapsz` rounds `sz` up to a 4096 boundary; `mmap(NULL, mapsz,
//!   PROT_READ|PROT_WRITE, MAP_ANON|MAP_PRIVATE, -1, 0)`. On
//!   `MAP_FAILED` the fallback is `calloc(1, sz)` (note: `sz`, *not*
//!   `mapsz`) and `add_region` is skipped; on success the whole
//!   `mapsz` range is registered. The block is never freed or
//!   unregistered, per thread.
//! - Unknown descriptor: returns null, allocating nothing; the trace
//!   line is printed only when `g_trace_imports` is set (re-read at
//!   the site).
//! - `__tlv_atexit` appends `(fn, arg)` to a thread-local LIFO stack
//!   (C grows 16, 32, 64…; the Rust `Vec` growth is unobservable).
//!   `drain_tlv_dtors` pops *before* calling (via
//!   `run_guest_handler` ≡ `run_guest_fn2(fn, arg, 0)`, result
//!   discarded) and loops until empty, so a destructor registered
//!   *during* the drain is also drained, next — before older entries
//!   still waiting underneath it. The stack array itself is retained.
//! - `tl_tcb_ptr` is allocated on first use only, `calloc(1, 4096)`,
//!   never freed, never `add_region`ed; a failed allocation leaves the
//!   slot null, yields address 0, and is retried on the next read.
//! - No locks are added: C scans into `g_tlv[]` and bootstraps without
//!   synchronization (scan runs in the loader phase; the block table
//!   and destructor stack are thread-local). Two threads racing a
//!   first bootstrap of the same image behave as in C — each thread
//!   has its own block and runs the init functions itself.
//!
//! TODOs (verify at integration; C behaviour is preserved as written):
//! - Storage is still C-owned and reached through the `extern "C"`
//!   statics below: `g_tlv`/`g_ntlv`/`g_tlv_key_counter`/
//!   `g_tlv_image_counter` (`hostcall.c:29`), `g_sections`/`g_nsections`/
//!   `g_slide` (loader.c), `g_trace_imports` (memory.c). Values are
//!   re-read at the same points C reads them (`g_nsections` per loop
//!   test, `g_ntlv` per descriptor, `g_trace_imports` at the trace
//!   site) and never cached across a call into guest/C code.
//! - The thread-local tables (`TLV_BLOCKS`, `TLS_TLV_DTORS`,
//!   `TL_TCB_PTR`) mirror C `_Thread_local` storage
//!   (`hostcall.c:30,1439-1440,1467-1468`). At integration they must be
//!   unified with the C storage — and `TL_TCB_PTR` with slice 54's —
//!   so the interpreter, bootstrap and drain paths all see the same
//!   per-thread state. The C growth formulas (blocks: 64, doubling
//!   until `> img`; dtors: 16, doubling) are reproduced logically in
//!   `grow_block_capacity`; C's unchecked `realloc` failure (null
//!   table dereferenced) becomes `Vec` abort-on-OOM here.
//! - `Section64` is defined locally (full `section_64` layout, 80
//!   bytes) and must be deduplicated with slices 37/45/48/49.
//!   `sectname_eq` reproduces `strcmp` up to the first NUL; all names
//!   matched here are ≤ 13 bytes, so the comparison is decided inside
//!   the field (a 16-byte non-terminated name would make C read on
//!   into `segname`).
//! - Counts are trusted as in C (non-negative, within arrays): a
//!   `g_nsections` beyond 1024, a null section slot beyond the loader's
//!   filled range, a negative `image_id` (unproducible from
//!   `scan_tlv_image`, whose counter starts at 0), or a `malloc`
//!   failure for `init_funcs`/`calloc` failure for the block combined
//!   with a non-zero template are states where C dereferences garbage
//!   or crashes. Rust guards only the null block copy and null
//!   `init_funcs` read (skipped copy/init, block still published as
//!   C publishes it); the rest stays a documented precondition.
//! - Dispatch integration: `host_call_dispatch` should map
//!   `_tlv_bootstrap`/`tlv_bootstrap` to
//!   `cpu.x[0] = handle_tlv_bootstrap_arg(cpu.x[0])` and the four
//!   atexit spellings (`__tlv_atexit`, `_tlv_atexit`,
//!   `__cxa_thread_atexit`, `_cxa_thread_atexit`) to
//!   `cpu.x[0] = handle_tlv_atexit_arg(cpu.x[0], cpu.x[1])`, each
//!   followed by `cpu.pc = strip_pac(cpu.x[30])` as in C
//!   (`hostcall.c:1729-1739`). `Cpu`/`strip_pac` belong to the
//!   interp/hostcall slices and are deliberately not redefined here.
//! - `scan_tlv_image` / `drain_tlv_dtors` are plain Rust `pub fn`s;
//!   give them `#[no_mangle] extern "C"` shims (or rename at the call
//!   sites in the loader/main slices) when C callers retire.
//! - Trace output uses `eprintln!` (same text) instead of
//!   `fprintf(stderr, …)`; buffering/locking may differ.
//! - Not ported (no C counterpart to preserve): per-thread `cpu.tpidr`
//!   storage, `MSR TPIDR_EL0` write-back to `tl_tcb_ptr`, munmapping
//!   blocks at thread exit, and any synchronization around `g_tlv[]`.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::os::raw::{c_int, c_long};
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (C literals, named once)
// ---------------------------------------------------------------------------

/// `g_tlv[8192]` capacity (`hostcall.c:29`); the scan stops there.
pub const MAX_TLV: usize = 8192;
/// `g_sections[1024]` capacity (`tl.h:114`).
pub const MAX_SECTIONS: usize = 1024;
/// Page granularity hard-coded in the C bootstrap (`4095`/`~4095ULL`).
pub const PAGE_SIZE: u64 = 0x1000;
/// `PROT_*` / `MAP_*` bits from `<sys/mman.h>` on the macOS host, as in
/// `mmap(NULL, mapsz, PROT_READ|PROT_WRITE, MAP_ANON|MAP_PRIVATE, -1, 0)`.
pub const PROT_READ: c_int = 0x1;
pub const PROT_WRITE: c_int = 0x2;
pub const MAP_PRIVATE: c_int = 0x0002;
#[cfg(target_os = "macos")]
pub const MAP_ANON: c_int = 0x1000;
#[cfg(not(target_os = "macos"))]
pub const MAP_ANON: c_int = 0x20;
/// `MAP_FAILED`: `(void *)-1`.
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

/// Darwin TLS descriptor (`__thread_vars` entry, 24 bytes): the scan
/// stamps the key at `desc + 8`, the bootstrap reads the offset at
/// `desc + 16`. Field `+0` is never touched by this slice.
pub const TLV_DESC_KEY_OFFSET: u64 = 8;
pub const TLV_DESC_OFFSET_OFFSET: u64 = 16;
pub const TLV_DESC_SIZE: u64 = 24;
/// Fallback block size when `template_size == 0` (`… ? … : 64`).
pub const DEFAULT_TLV_BLOCK_SIZE: u64 = 64;
/// TCB block size from the interpreter's `calloc(1, 4096)`.
pub const TCB_SIZE: usize = 4096;
/// First `tlv_blocks` capacity in C (`cap ? cap*2 : 64`).
pub const INITIAL_TLV_BLOCKS_CAP: usize = 64;
/// First `tls_tlv_dtors` capacity in C (`cap ? cap*2 : 16`); the Rust
/// `Vec` grows amortized, so this is documentary.
pub const INITIAL_TLV_DTORS_CAP: usize = 16;

// ---------------------------------------------------------------------------
// Types defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// `TlvDesc` (`tl.h:100`). `#[repr(C)]` keeps the C field order/layout
/// so the records can live in the C-owned `g_tlv[]` array:
/// `desc_addr` 0, `image_id` 8, `template_addr` 16, `template_size` 24,
/// `init_funcs` 32, `n_init_funcs` 40, `key` 44 — 56 bytes total.
/// `init_funcs` is the image-wide `malloc`'d snapshot shared by every
/// record of the image; it is never freed.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TlvDesc {
    pub desc_addr: u64,
    pub image_id: c_int,
    pub template_addr: u64,
    pub template_size: u64,
    pub init_funcs: *mut u64,
    pub n_init_funcs: c_int,
    pub key: c_int,
}

/// `struct section_64` (80 bytes) from `<mach-o/loader.h>`; only
/// `sectname`/`addr`/`size` are read here, the rest keeps the layout
/// honest for the `g_sections[]` pointer array.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Section64 {
    pub sectname: [u8; 16],
    pub segname: [u8; 16],
    pub addr: u64,
    pub size: u64,
    pub offset: u32,
    pub align: u32,
    pub reloff: u32,
    pub nreloc: u32,
    pub flags: u32,
    pub reserved1: u32,
    pub reserved2: u32,
    pub reserved3: u32,
}

/// `TlvDtor` (`hostcall.c:1466`): one `__tlv_atexit(fn, arg)`
/// registration. The C field `fn` is spelled `fn_addr` here.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TlvDtor {
    pub fn_addr: u64,
    pub arg: u64,
}

const _: () = assert!(std::mem::size_of::<TlvDesc>() == 48);
const _: () = assert!(std::mem::size_of::<Section64>() == 80);
const _: () = assert!(std::mem::size_of::<TlvDtor>() == 16);

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    // TLS registry storage (hostcall.c:29, declared tl.h:101-102).
    pub static mut g_tlv: [TlvDesc; MAX_TLV];
    pub static mut g_ntlv: c_int;
    pub static mut g_tlv_key_counter: c_int;
    pub static mut g_tlv_image_counter: c_int;
    // Current-image loader state (tl.h:109,113-114), read by the scan.
    pub static mut g_sections: [*mut Section64; MAX_SECTIONS];
    pub static mut g_nsections: c_int;
    pub static mut g_slide: u64;
    // Tracing switch (memory.c, declared tl.h:38).
    pub static mut g_trace_imports: bool;

    /// `rd_mem(addr, size)` (`tl.h:54`): validated guest read. The
    /// bootstrap uses size 8, as in C.
    pub fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `wr_mem(addr, v, size)` (`tl.h:55`): validated guest write of
    /// the descriptor key. The scan uses size 8, as in C.
    pub fn wr_mem(addr: u64, value: u64, size: c_int);
    /// `add_region(lo, hi)` (`tl.h:51`): register a host range as a
    /// guest region (called only on mmap success, never for the
    /// calloc fallback).
    pub fn add_region(lo: u64, hi: u64);
    /// `run_guest_fn2(fn, a0, a1) -> int64_t` (`tl.h:89`,
    /// `hostcall.c:1406`): saves/restores the CPU, runs `fn` on the
    /// handler stack. May re-enter this slice (bootstrap/atexit).
    pub fn run_guest_fn2(func: u64, a0: u64, a1: u64) -> i64;

    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: c_long)
        -> *mut c_void;
    fn malloc(size: usize) -> *mut c_void;
    fn calloc(count: usize, size: usize) -> *mut c_void;
}

/// `run_guest_handler(fn, arg)` (`hostcall.c:1417`): the destructor
/// call form — `run_guest_fn2(fn, arg, 0)`, result discarded. The
/// caller must not hold any `RefCell` borrow of this slice's
/// thread-locals across it (guest code may re-enter).
fn run_guest_handler(func: u64, arg: u64) {
    // SAFETY: plain integer arguments, as in C; `run_guest_fn2`
    // saves/restores the interpreter CPU around the guest call.
    let _ = unsafe { run_guest_fn2(func, arg, 0) };
}

// ---------------------------------------------------------------------------
// Thread-local state (mirrors C `_Thread_local` storage; see TODOs)
// ---------------------------------------------------------------------------

thread_local! {
    /// `tlv_blocks`/`tlv_blocks_cap` (`hostcall.c:1439-1440`): per
    /// thread, per image-id block base (null = not yet bootstrapped on
    /// this thread). The `Vec` length is the logical C capacity: slots
    /// `[0, len)` exist and are null-initialized, as C's realloc+memset
    /// leaves them. No borrow is ever held across a guest call.
    pub static TLV_BLOCKS: RefCell<Vec<*mut u8>> = RefCell::new(Vec::new());
    /// `tls_tlv_dtors` list (`hostcall.c:1467-1468`): this thread's
    /// `__tlv_atexit` registrations, LIFO. Popped before each call in
    /// [`drain_tlv_dtors`], again with no borrow held across the call.
    pub static TLS_TLV_DTORS: RefCell<Vec<TlvDtor>> = RefCell::new(Vec::new());
    /// `tl_tcb_ptr` (`hostcall.c:30`): lazily allocated TCB, never
    /// freed. Same storage slice 54 mirrors as `TL_TCB_PTR`; unify at
    /// integration.
    pub static TL_TCB_PTR: Cell<*mut u8> = Cell::new(ptr::null_mut());
}

// ---------------------------------------------------------------------------
// Small helpers mirroring individual C expressions
// ---------------------------------------------------------------------------

/// C `strcmp(field, name) == 0` for a 16-byte Mach-O name field: bytes
/// must match up to the field's first NUL, which must coincide with
/// the literal's end. All literals used here are ≤ 13 bytes, so the
/// result is decided before byte 16 (see TODOs).
fn sectname_eq(field: &[u8; 16], name: &[u8]) -> bool {
    for (i, &b) in field.iter().enumerate() {
        let lit = if i < name.len() { name[i] } else { 0 };
        if b != lit {
            return false;
        }
        if b == 0 {
            return true;
        }
    }
    name.len() >= 16
}

/// The C block-table growth: `nc = cap ? cap*2 : 64; while (nc <= img)
/// nc *= 2;`. `cap` is the logical capacity (the `Vec` length).
fn grow_block_capacity(cap: usize, img: usize) -> usize {
    let mut nc = if cap == 0 {
        INITIAL_TLV_BLOCKS_CAP
    } else {
        cap * 2
    };
    while nc <= img {
        nc *= 2;
    }
    nc
}

/// Grow `TLV_BLOCKS` so slot `img` exists (new slots null), exactly
/// the `if (img >= tlv_blocks_cap) { … }` head of
/// `tl_tlv_bootstrap_impl`. Short borrow; no guest call inside.
fn tlv_blocks_ensure(img: usize) {
    TLV_BLOCKS.with(|blocks| {
        let mut blocks = blocks.borrow_mut();
        if img >= blocks.len() {
            let nc = grow_block_capacity(blocks.len(), img);
            blocks.resize(nc, ptr::null_mut());
        }
    });
}

/// `tlv_blocks[img]` (null when unbootstrapped on this thread).
/// Caller ensures capacity first, as C does.
fn tlv_blocks_get(img: usize) -> *mut u8 {
    TLV_BLOCKS.with(|blocks| {
        blocks
            .borrow()
            .get(img)
            .copied()
            .unwrap_or(ptr::null_mut())
    })
}

/// `tlv_blocks[img] = blk` — the publish-before-init store. Ensures
/// capacity defensively (no guest code runs between the ensure at
/// bootstrap entry and this store, so this is normally a no-op).
fn tlv_blocks_publish(img: usize, blk: *mut u8) {
    tlv_blocks_ensure(img);
    TLV_BLOCKS.with(|blocks| {
        let mut blocks = blocks.borrow_mut();
        if img < blocks.len() {
            blocks[img] = blk;
        }
    });
}

/// `(char *)blk + off` as in C, computed on the integer address so a
/// (double-OOM) null block plus offset behaves like the C pointer
/// arithmetic instead of being Rust UB at `ptr.add`.
fn blk_plus_off(blk: *mut u8, off: u64) -> *mut c_void {
    (blk as usize).wrapping_add(off as usize) as *mut c_void
}

// ---------------------------------------------------------------------------
// Descriptor scan (loader.c:354-382)
// ---------------------------------------------------------------------------

/// Port of `scan_tlv_image` (`loader.c:354`): register one `TlvDesc`
/// per `__thread_vars` descriptor of the currently active image.
///
/// The template and init list are image-wide: `__thread_data` sets
/// `template_addr = sec.addr + g_slide` and `template_size = sec.size`
/// (last such section wins), each `__thread_bss` *adds* its size to
/// `template_size` (so a bss section seen before any data section is
/// overwritten by the data size — order matters, as in C),
/// `__thread_init` sets `n_init_funcs = size / 8` and, when positive,
/// `malloc`-copies the function addresses from `sec.addr + g_slide`.
/// `image_id` is the post-incremented `g_tlv_image_counter` (consumed
/// even when the image has no variables); each descriptor then gets
/// `key = ++g_tlv_key_counter`, written to guest memory at
/// `desc + 8` with `wr_mem`, until the 8192-record table fills.
pub fn scan_tlv_image() {
    let mut tmpl_addr: u64 = 0;
    let mut tmpl_size: u64 = 0;
    let mut init_funcs: *mut u64 = ptr::null_mut();
    let mut n_init: c_int = 0;

    // First pass: template + init functions. `g_nsections` and
    // `g_slide` are re-read per iteration/access, as in C.
    let mut si: c_int = 0;
    while si < unsafe { g_nsections } {
        if si < 0 || si as usize >= MAX_SECTIONS {
            break; // C would index past g_sections[]; unreachable for loader-filled counts
        }
        // SAFETY: loader invariant — slots `[0, g_nsections)` hold
        // pointers to live `section_64`s of globally mapped memory.
        let sec = unsafe { g_sections[si as usize] };
        if !sec.is_null() {
            let sectname = unsafe { (*sec).sectname };
            let addr = unsafe { (*sec).addr };
            let size = unsafe { (*sec).size };
            if sectname_eq(&sectname, b"__thread_data") {
                tmpl_addr = addr.wrapping_add(unsafe { g_slide });
                tmpl_size = size;
            } else if sectname_eq(&sectname, b"__thread_bss") {
                tmpl_size = tmpl_size.wrapping_add(size);
            } else if sectname_eq(&sectname, b"__thread_init") {
                n_init = (size / 8) as c_int;
                if n_init > 0 {
                    // SAFETY: C does not check this `malloc`; a null
                    // result would crash on the copy below just as in
                    // C (documented precondition, see TODOs). The
                    // source is the mapped guest image memory C
                    // `memcpy`s from directly.
                    init_funcs = unsafe { malloc(n_init as usize * 8) } as *mut u64;
                    let src = addr.wrapping_add(unsafe { g_slide }) as *const u64;
                    // SAFETY: `n_init * 8` bytes at the (possibly
                    // unaligned) source, `malloc`'d destination of the
                    // same size — the C `memcpy` verbatim.
                    unsafe {
                        ptr::copy_nonoverlapping(src, init_funcs, n_init as usize);
                    }
                }
            }
        }
        si += 1;
    }

    // `int image_id = g_tlv_image_counter++;` — consumed unconditionally.
    let image_id = unsafe { g_tlv_image_counter };
    unsafe { g_tlv_image_counter = image_id.wrapping_add(1) };

    // Second pass: one record per `__thread_vars` descriptor.
    let mut si: c_int = 0;
    while si < unsafe { g_nsections } {
        if si < 0 || si as usize >= MAX_SECTIONS {
            break;
        }
        // SAFETY: same loader invariant as above.
        let sec = unsafe { g_sections[si as usize] };
        let is_thread_vars =
            !sec.is_null() && sectname_eq(&unsafe { (*sec).sectname }, b"__thread_vars");
        if is_thread_vars {
            let addr = unsafe { (*sec).addr };
            let size = unsafe { (*sec).size };
            let slide = unsafe { g_slide };
            let count = size / TLV_DESC_SIZE;
            let mut i: u64 = 0;
            // C loop condition re-reads `g_ntlv` every iteration.
            while i < count && unsafe { g_ntlv } < MAX_TLV as c_int {
                let desc = addr
                    .wrapping_add(slide)
                    .wrapping_add(i.wrapping_mul(TLV_DESC_SIZE));
                // `rec->key = ++g_tlv_key_counter;`
                let key = unsafe { g_tlv_key_counter }.wrapping_add(1);
                unsafe { g_tlv_key_counter = key };
                // SAFETY: the loop condition guarantees
                // `0 <= g_ntlv < 8192` for loader-produced counts, so
                // the index is in bounds (negative-count states are
                // the documented C-UB precondition).
                let idx = unsafe { g_ntlv } as usize;
                unsafe {
                    let rec = &mut g_tlv[idx];
                    rec.desc_addr = desc;
                    rec.image_id = image_id;
                    rec.template_addr = tmpl_addr;
                    rec.template_size = tmpl_size;
                    rec.init_funcs = init_funcs;
                    rec.n_init_funcs = n_init;
                    rec.key = key;
                    // `wr_mem(desc+8, (uint64_t)rec->key, 8)` — the
                    // `i32 as u64` conversion sign-extends like C.
                    wr_mem(desc.wrapping_add(TLV_DESC_KEY_OFFSET), key as u64, 8);
                    g_ntlv = g_ntlv.wrapping_add(1);
                }
                i += 1;
            }
        }
        si += 1;
    }
}

// ---------------------------------------------------------------------------
// Bootstrap (hostcall.c:1441-1465, wrapper :27)
// ---------------------------------------------------------------------------

/// Port of `tl_tlv_bootstrap_impl` (`hostcall.c:1441`): resolve a
/// guest TLS descriptor to this thread's block for its image and
/// return `block + offset`, allocating, templating and initializing
/// the block on first use *on this thread*.
///
/// The record's fields are copied out before any guest call: the init
/// functions may re-enter (and a dependency scan may even append
/// records) while they run, and C's locals (`blk`, `off`) already
/// insulate the return value the same way. Returns null for an
/// unknown descriptor (with the `g_trace_imports` trace, re-read at
/// the site).
pub fn tl_tlv_bootstrap_impl(desc_ptr: *mut c_void) -> *mut c_void {
    let desc = desc_ptr as usize as u64;

    let mut found: Option<TlvDesc> = None;
    let ntlv = unsafe { g_ntlv };
    let mut i: c_int = 0;
    while i < ntlv {
        if i < 0 || i as usize >= MAX_TLV {
            break; // C would read past g_tlv[]; unreachable for sane counts
        }
        // SAFETY: `i < g_ntlv <= 8192` for loader-produced states.
        let rec = unsafe { g_tlv[i as usize] };
        if rec.desc_addr == desc {
            found = Some(rec);
            break;
        }
        i += 1;
    }
    let rec = match found {
        Some(rec) => rec,
        None => {
            if unsafe { g_trace_imports } {
                eprintln!("tl-run: _tlv_bootstrap unknown descriptor {desc_ptr:p}");
            }
            return ptr::null_mut();
        }
    };

    // A negative image id cannot be produced by `scan_tlv_image`
    // (counter starts at 0); C's table indexing is UB there, so Rust
    // refuses instead of indexing negatively (see TODOs).
    if rec.image_id < 0 {
        return ptr::null_mut();
    }
    let img = rec.image_id as usize;

    // Grow first, then read the offset, then check the cache —
    // exactly the C ordering, so the offset is re-read from guest
    // memory on every call, hit or miss.
    tlv_blocks_ensure(img);
    let off = unsafe { rd_mem(desc.wrapping_add(TLV_DESC_OFFSET_OFFSET), 8) };
    let cached = tlv_blocks_get(img);
    if !cached.is_null() {
        return blk_plus_off(cached, off);
    }

    let sz: u64 = if rec.template_size != 0 {
        rec.template_size
    } else {
        DEFAULT_TLV_BLOCK_SIZE
    };
    let mapsz: u64 = sz
        .wrapping_add(PAGE_SIZE - 1)
        & !(PAGE_SIZE - 1);

    // SAFETY: constant arguments as in C; the result is a valid
    // `mapsz`-byte RW anonymous mapping or `MAP_FAILED`.
    let mut blk = unsafe {
        mmap(
            ptr::null_mut(),
            mapsz as usize,
            PROT_READ | PROT_WRITE,
            MAP_ANON | MAP_PRIVATE,
            -1,
            0,
        )
    } as *mut u8;
    if blk == MAP_FAILED as *mut u8 {
        // Fallback is `calloc(1, sz)` — `sz`, not the rounded size —
        // and is *not* registered with `add_region`, as in C.
        // SAFETY: constant arguments; valid `sz`-byte zeroed block or
        // null on (double) failure.
        blk = unsafe { calloc(1, sz as usize) } as *mut u8;
    } else {
        let lo = blk as usize as u64;
        unsafe { add_region(lo, lo.wrapping_add(mapsz)) };
    }

    if rec.template_addr != 0 && rec.template_size != 0 && !blk.is_null() {
        let copy_len = rec.template_size.min(sz) as usize;
        // SAFETY: source is the mapped guest image's `__thread_data`
        // that C `memcpy`s directly (no `rd_mem` check); destination
        // is the fresh block of at least `sz` derived bytes. The null
        // guard only covers the double-OOM state where C crashes.
        unsafe {
            ptr::copy_nonoverlapping(
                rec.template_addr as *const u8,
                blk,
                copy_len,
            );
        }
    }

    // Publish BEFORE running any init function: a re-entrant
    // `_tlv_bootstrap` from an init function must hit this slot and
    // return the same block instead of allocating/initializing again.
    // No borrow is held across the guest calls below.
    tlv_blocks_publish(img, blk);

    if !rec.init_funcs.is_null() {
        let mut j: c_int = 0;
        while j < rec.n_init_funcs {
            // Read each entry fresh from the shared snapshot, as C
            // reads `rec->init_funcs[i]` per iteration.
            // SAFETY: `j < n_init_funcs` and the scan `malloc`'d that
            // many entries; the null case is guarded above.
            let func = unsafe { rec.init_funcs.add(j as usize).read_unaligned() };
            // SAFETY: plain integer arguments, as in C; the result
            // is discarded and CPU state restored inside.
            let _ = unsafe { run_guest_fn2(func, blk as usize as u64, 0) };
            j += 1;
        }
    }

    blk_plus_off(blk, off)
}

/// Port of `tl_tlv_bootstrap_host` (`hostcall.c:27`): the extern "C"
/// function pointer `resolve_symbol` returns for `_tlv_bootstrap` /
/// `tlv_bootstrap` imports, so guest code calling through an import
/// slot lands in the same implementation.
#[no_mangle]
pub extern "C" fn tl_tlv_bootstrap_host(desc: *mut c_void) -> *mut c_void {
    tl_tlv_bootstrap_impl(desc)
}

/// The value the interpreter dispatch stores back
/// (`cpu.x[0] = (uint64_t)impl(cpu.x[0])`, `hostcall.c:1730`); the
/// caller's `pc = strip_pac(cpu.x[30])` step stays with the dispatch
/// slice (see TODOs).
pub fn handle_tlv_bootstrap_arg(desc_arg: u64) -> u64 {
    tl_tlv_bootstrap_impl(desc_arg as *mut c_void) as usize as u64
}

// ---------------------------------------------------------------------------
// Thread-exit destructors (hostcall.c:1466-1474, registration :1733-1739)
// ---------------------------------------------------------------------------

/// Register one thread-exit destructor: the append half of the
/// `__tlv_atexit` dispatch (`tls_tlv_dtors[nt++] = {x0, x1}`, growing
/// x2 from 16 in C). Short borrow — safe to call re-entrantly from
/// guest init/destructor code.
pub fn tlv_atexit_register(func: u64, arg: u64) {
    TLS_TLV_DTORS.with(|dtors| {
        dtors.borrow_mut().push(TlvDtor {
            fn_addr: func,
            arg,
        });
    });
}

/// The dispatch result: registration, then `cpu.x[0] = 0`
/// (`hostcall.c:1735-1738`). The caller's
/// `pc = strip_pac(cpu.x[30])` step stays with the dispatch slice.
pub fn handle_tlv_atexit_arg(func: u64, arg: u64) -> u64 {
    tlv_atexit_register(func, arg);
    0
}

/// Port of `drain_tlv_dtors` (`hostcall.c:1469`): run this thread's
/// destructors LIFO via `run_guest_handler` until the stack is empty.
/// Each entry is popped *before* its call (no borrow held across the
/// guest call), so destructors registered during the drain are
/// drained too, ahead of the older entries beneath them. Called at
/// main exit and at guest thread exit in C.
pub fn drain_tlv_dtors() {
    loop {
        let next = TLS_TLV_DTORS.with(|dtors| dtors.borrow_mut().pop());
        match next {
            Some(d) => run_guest_handler(d.fn_addr, d.arg),
            None => break,
        }
    }
}

// ---------------------------------------------------------------------------
// TCB pointer (hostcall.c:30, lazy allocation at interp.c:116)
// ---------------------------------------------------------------------------

/// Lazily allocate the TCB exactly as the interpreter's TPIDR_EL0 read
/// does: if the slot is null, `calloc(1, 4096)` (zeroed; null on
/// failure, leaving the slot null so the next read retries). Returns
/// the slot as a guest-visible integer address — 0 when allocation
/// failed, as in C. The parameter form mirrors slice 54's
/// `tcb_ptr_or_alloc` so the two can be merged onto one storage.
pub fn tl_tcb_ptr_or_alloc(slot: &mut *mut u8) -> u64 {
    if slot.is_null() {
        // SAFETY: constant arguments, as in C; the result is a valid
        // 4096-byte zeroed allocation or null on failure.
        *slot = unsafe { calloc(1, TCB_SIZE) } as *mut u8;
    }
    *slot as usize as u64
}

/// This thread's TCB pointer, allocating on first use (the
/// `if (!tl_tcb_ptr) tl_tcb_ptr = calloc(1, 4096)` half of
/// `interp.c:116`).
pub fn tl_tcb_ptr() -> *mut u8 {
    TL_TCB_PTR.with(|slot| {
        let mut ptr = slot.get();
        tl_tcb_ptr_or_alloc(&mut ptr);
        slot.set(ptr);
        ptr
    })
}

/// The value an `MRS Xt, TPIDR_EL0` writes: this thread's TCB address
/// (0 if allocation failed). The MRS decode itself belongs to the
/// interp slices (01/09/54).
pub fn tl_tcb_addr() -> u64 {
    tl_tcb_ptr() as usize as u64
}
