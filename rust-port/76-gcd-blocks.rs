//! Slice 76: GCD block proxies — guest blocks forwarded to host libdispatch
//! via the `dispatch_*_f` function-pointer variants plus a host trampoline,
//! and the `_Block_copy`/`_Block_release` guest passthrough.
//!
//! C sources ported:
//! - `src/hostcall.c:1609-1617` — `guest_block_invoke`: a block pointer is a
//!   guest block iff it is at least `0x100000000`, the word at `block + 16`
//!   (the invoke pointer, see `GuestBlock` below) can be read fault-safely,
//!   and that invoke address is non-zero and inside a guest region (4-byte
//!   probe). On success the invoke address is returned; the C out-param is
//!   only written on success.
//! - `src/hostcall.c:1618-1624` — `tl_block_trampoline`: the
//!   `void (*)(void *)` work function handed to libdispatch. It re-derives
//!   the invoke pointer from its context argument at *execution* time,
//!   then calls the guest invoke through `guest_call_imp_regs` with
//!   `gp[0] = recv = block`, all-zero FP registers, no stack arguments and
//!   `x8 = 0`. Its return value is discarded.
//! - `src/hostcall.c:1625-1633` — `tl_resolve_dispatch_f`: the lazy resolver
//!   for the `dispatch_*_f` symbols, with its fixed 8-entry name cache.
//! - `src/hostcall.c:1635-1675` — the GCD/`_Block_*` prefix of
//!   `host_call_dispatch`: `_Block_copy` (1639-1641), `_Block_release`
//!   (1642-1644), `dispatch_async`/`dispatch_sync` (1645-1656),
//!   `dispatch_once` (1657-1665) and `dispatch_after` (1666-1674). Only
//!   this prefix is ported; the remaining intercepts and the generic tail
//!   of `host_call_dispatch` belong to other slices.
//! - Referenced, declared `extern "C"` below (not ported here):
//!   `guest_safe_rd64` (`hostcall.c:742-746`, the `sigsetjmp`-guarded read),
//!   `guest_call_imp_regs` (`hostcall.c:465-501`, re-enters the interpreter),
//!   `tl_host_call` (`tl.h:28-29`, the assembly host-call trampoline),
//!   `in_regions` (`tl.h:53`), `strip_pac_impl` (`tl.h:56-58`), and the
//!   thread-local `Cpu cpu` (`tl.h:61-63`).
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - The base name is the import name with exactly one leading `_`
//!   stripped if present (`hostcall.c:1637`). So `_Block_copy` matches via
//!   its second spelling `"Block_copy"`, `__Block_copy` via the first, and
//!   `__dispatch_async` matches nothing at all. Both spellings are kept
//!   literally below, as in C.
//! - Guest `_Block_copy` is a no-op (leak model): `x0` keeps the block
//!   pointer, `pc = strip_pac(x[30])`, handled. The block is never copied
//!   and the host `_Block_copy` is never called on it. Guest
//!   `_Block_release` likewise frees nothing: `x0 = 0`, `pc` set, handled.
//!   Non-guest blocks fall through untouched to the generic tail.
//! - `dispatch_async`/`dispatch_sync`: with a guest block in `x[1]` the
//!   call becomes `dispatch_async_f`/`dispatch_sync_f(queue=x0,
//!   ctx=x[1], work=tl_block_trampoline, 0, 0, 0)` via `tl_host_call`, and
//!   `x0` is overwritten with that call's return. If the `_f` symbol
//!   cannot be resolved, C prints
//!   `tl-run: %s with guest block but %s unavailable -> dropping block`,
//!   sets `x0 = 0`, sets `pc`, and returns handled — the block is dropped,
//!   *not* passed to the host `dispatch_async`.
//! - `dispatch_once`: with a guest block the call becomes
//!   `dispatch_once_f(predicate=x0, ctx=x[1], work=tl_block_trampoline,
//!   0, 0, 0)`, its return is discarded, and `x0` is left holding the
//!   original predicate pointer (C never writes it). If `dispatch_once_f`
//!   is unresolved there is no else arm and no log line: control falls
//!   through to the generic tail with the guest block — asymmetry with
//!   async/sync preserved exactly.
//! - `dispatch_after`: the block is `x[2]` (after `when=x0`, `queue=x1`).
//!   Resolved: `dispatch_after_f(x0, x1, x2, tl_block_trampoline, 0, 0)`,
//!   return discarded, then `x0 = 0` explicitly. Unresolved: silent
//!   fall-through, as for `dispatch_once`.
//! - The invoke pointer computed by the intercept checks (`binv` in C) is
//!   discarded in every arm; only its validity matters. The trampoline
//!   re-reads and re-validates it when libdispatch eventually runs the
//!   work function, so a block whose invoke word changed (or became
//!   invalid) between enqueue and execution behaves as it does in C.
//! - Every handled arm sets `pc = strip_pac(x[30])` and leaves all other
//!   registers (including `x[30]` itself) untouched. Fall-through leaves
//!   the whole CPU untouched and performs no resolution: the resolver is
//!   only consulted after a guest block has been confirmed.
//! - The resolver caches by name *content* (`strcmp`), caches even a null
//!   (unresolved) result forever, holds at most 8 names, and re-resolves
//!   (including re-`dlopen`ing libdispatch) on every call for a 9th name.
//!   Dev.: C stores the caller's `const char *` and races on the cache
//!   arrays with no lock; Rust stores an owned copy of the name bytes and
//!   guards the cache with a `Mutex`, loading outside the lock. The only
//!   externally observable differences are the removed races and possible
//!   duplicate loads/inserts under concurrency, where first-insert wins
//!   and every load yields the same symbol anyway.
//!
//! Integration TODOs:
//! - Merge the locally defined `Cpu`/`CPU`, the `extern "C"` block, and
//!   the `GcdBlockHost` trait with the shared definitions of slices
//!   01/54/75 (all define the same CPU thread-local); this file is
//!   intentionally self-contained until then.
//! - `guest_safe_rd64` and `guest_call_imp_regs` are `static` in C. At
//!   integration they must lose `static` (or be replaced by the Rust
//!   slices that own them) so the extern declarations below link. The
//!   fault guard in `guest_safe_rd64` relies on C's signal/`sigsetjmp`
//!   machinery and stays on the C side for now; do not replace it with a
//!   bare `ptr::read` in Rust — that would turn a guest fault into UB
//!   instead of a clean "not a guest block" answer.
//! - Wire `try_gcd_block_intercept_current` at the very top of
//!   `host_call_dispatch`, before the `NSGetExecutablePath` intercept
//!   (`hostcall.c:1676`): `Handled` maps to C's `return`, `FallThrough`
//!   continues into the rest of the C body. The C-ABI adapter for the
//!   `name` argument (`*const c_char` -> `&str`, non-UTF-8 cannot match
//!   any ASCII target name and therefore falls through) belongs to that
//!   wiring; `tl_block_trampoline` is already exported under its C name.
//! - `tl_block_trampoline` must stay a plain function with no captured
//!   state: libdispatch receives only its address plus the guest block
//!   pointer as the opaque context (the `_f` variants do not copy or
//!   retain the context, unlike the block variants). Block lifetime is
//!   therefore the guest memory backing the block, which the `_Block_copy`
//!   leak model above keeps stable and mapped.
//! - `RTLD_NOW`/`RTLD_GLOBAL`/`RTLD_DEFAULT` below are the Darwin values
//!   (this translator only runs on Darwin hosts); revisit if a non-Darwin
//!   host is ever targeted.
//! - Not ported (absent in C): `dispatch_apply`, `dispatch_group_*`,
//!   `dispatch_barrier_async`, `dispatch_once` with a *host* block,
//!   `dispatch_async` on a non-guest block, and any retain/release of the
//!   context. All of those reach the generic tail in C and still do here.

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CString};
use std::ptr;
use std::sync::Mutex;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// `memory.c` via `tl.h:53`: "`[addr, addr+size)` inside one guest
    /// region?" (C `_Bool`; `bool` has the same 1-byte repr, cf. slice 54).
    fn in_regions(addr: u64, size: u64) -> bool;
    /// `tl.h:56-58`: the `strip_pac` inline forwards to `strip_pac_impl`
    /// (`memory.c:181`, slice 54).
    fn strip_pac_impl(addr: u64) -> u64;
    /// `hostcall.c:742`: fault-guarded 8-byte read. 1 on success, 0 on a
    /// caught fault. `static` in C — see TODOs.
    fn guest_safe_rd64(addr: u64, out: *mut u64) -> c_int;
    /// `hostcall.c:465`: run a guest function with explicit register,
    /// stack-byte and `x8` state, saving/restoring `cpu`. `static` in C
    /// — see TODOs. `fp` is C `unsigned __int128 *`.
    fn guest_call_imp_regs(
        imp: u64,
        recv: u64,
        gp: *mut u64,
        fp: *mut u128,
        stackbytes: *mut u8,
        stacksz: c_int,
        x8: u64,
    ) -> c_int;
    /// `tl.h:28`, implemented in `host_call.s`: call a host function with
    /// six GP arguments and optional stack arguments. C `long` is `i64`
    /// on LP64 Darwin. Every GCD call site here passes a null stack
    /// pointer and count 0, exactly as in C.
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
    /// libc dynamic loading, declared directly (no libc crate).
    fn dlopen(path: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61` (`simd` is C's `v[32][2]`; the C flag `v`
/// is `v_overflow`). A fresh value is all-zero, matching the
/// zero-initialised C thread-local. Only `x` and `pc` are touched by
/// this slice, but the full layout is kept so the extern declarations
/// above stay ABI-compatible at integration.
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
// Guest block layout and constants (hostcall.c:1610-1616)
// ---------------------------------------------------------------------------

/// Guest block layout as read by `guest_block_invoke`: the invoke
/// pointer is the third word, at byte offset 16 — after `isa` (8 bytes)
/// and the packed `flags`/`reserved` pair (4 + 4 bytes) of the classic
/// `Block_literal`. Only the invoke word is ever dereferenced here; the
/// other fields exist to pin the offset.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GuestBlock {
    pub isa: *const c_void,
    pub flags: u32,
    pub reserved: u32,
    /// Address of the guest invoke function (`block + 16`).
    pub invoke: u64,
}

/// Byte offset of the invoke pointer within a guest block.
/// `hostcall.c:1613` reads `block + 16`; kept as a named constant so the
/// layout assumption has exactly one spelling.
pub const BLOCK_INVOKE_OFFSET: u64 = 16;

/// Minimum block address: `hostcall.c:1611` rejects `block < 0x100000000`
/// before any read (null and low/impostor pointers are never dereferenced).
pub const BLOCK_MIN_ADDR: u64 = 0x1_0000_0000;

/// Region probe size for the invoke pointer: `in_regions(inv, 4)`.
pub const BLOCK_INVOKE_PROBE_SIZE: u64 = 4;

/// `dlopen` flags from `hostcall.c:1628`: `RTLD_NOW | RTLD_GLOBAL`.
/// Darwin values (`RTLD_NOW = 2`, `RTLD_GLOBAL = 0x8`); see TODOs.
pub const RTLD_NOW: c_int = 2;
pub const RTLD_GLOBAL: c_int = 0x8;
/// Darwin `RTLD_DEFAULT` is `(void *)-2`.
pub const RTLD_DEFAULT: *mut c_void = -2_isize as *mut c_void;

/// Host libdispatch path from `hostcall.c:1628` (NUL included).
pub const LIBDISPATCH_PATH: &[u8] = b"/usr/lib/system/libdispatch.dylib\0";

/// Resolved `_f` entry points (hostcall.c:1647, 1659, 1668).
pub const DISPATCH_ASYNC_F: &str = "dispatch_async_f";
pub const DISPATCH_SYNC_F: &str = "dispatch_sync_f";
pub const DISPATCH_ONCE_F: &str = "dispatch_once_f";
pub const DISPATCH_AFTER_F: &str = "dispatch_after_f";

/// Cache capacity of `tl_resolve_dispatch_f`: `static void *cache[8]`.
pub const DISPATCH_F_CACHE_CAP: usize = 8;

// ---------------------------------------------------------------------------
// Host operations the block logic needs (real impl below, fakes in tests)
// ---------------------------------------------------------------------------

/// The C-side operations used by the GCD block proxies, gathered behind
/// one trait so the intercept logic can be exercised against recording
/// fakes. The production implementation is [`RealGcdBlockHost`]; every
/// method maps one-to-one onto a C call at the sites noted.
pub trait GcdBlockHost {
    /// `guest_safe_rd64(addr, &out)`: fault-guarded word read.
    fn safe_rd64(&mut self, addr: u64) -> Option<u64>;

    /// `in_regions(addr, size)`.
    fn in_regions(&mut self, addr: u64, size: u64) -> bool;

    /// `strip_pac(addr)`; used only for `pc = strip_pac(x[30])`.
    fn strip_pac(&self, addr: u64) -> u64;

    /// `tl_resolve_dispatch_f(name)`: lazily resolved (and cached) host
    /// `dispatch_*_f` entry point, as an address. `None` is a cached or
    /// uncached null, exactly as the C resolver returns it.
    fn resolve_dispatch_f(&mut self, name: &str) -> Option<usize>;

    /// `tl_host_call(fn, args..., NULL, 0)`. All GCD sites pass no
    /// stack arguments.
    fn host_call(&mut self, fn_addr: usize, args: [i64; 6]) -> i64;

    /// `guest_call_imp_regs(imp, recv, gp, fp, stack, stack_len, x8)`.
    /// The block trampoline always passes `None` stack bytes and `x8 = 0`.
    fn call_imp_regs(
        &mut self,
        imp: u64,
        recv: u64,
        gp: [u64; 8],
        fp: [u128; 8],
        stack: Option<&[u8]>,
        x8: u64,
    ) -> c_int;

    /// Address of the host trampoline work function, passed to every
    /// `dispatch_*_f` call as its work-function argument
    /// (`(uintptr_t)tl_block_trampoline` in C).
    fn trampoline_addr(&self) -> usize {
        block_trampoline_addr()
    }

    /// The drop diagnostic of `hostcall.c:1653`. Default mirrors the C
    /// `fprintf(stderr, ...)` text byte for byte (`%s`/`%s` substituted).
    fn log_dropped_block(&mut self, bn: &str, fname: &str) {
        eprintln!("tl-run: {bn} with guest block but {fname} unavailable -> dropping block");
    }
}

/// Production [`GcdBlockHost`] backed by the C functions declared above.
pub struct RealGcdBlockHost;

impl GcdBlockHost for RealGcdBlockHost {
    fn safe_rd64(&mut self, addr: u64) -> Option<u64> {
        let mut out: u64 = 0;
        // SAFETY: `guest_safe_rd64` arms its fault guard around the read
        // and writes `out` only on success, as at every C call site.
        let ok = unsafe { guest_safe_rd64(addr, &mut out) };
        if ok != 0 {
            Some(out)
        } else {
            None
        }
    }

    fn in_regions(&mut self, addr: u64, size: u64) -> bool {
        // SAFETY: plain integer arguments, as in C.
        unsafe { in_regions(addr, size) }
    }

    fn strip_pac(&self, addr: u64) -> u64 {
        // SAFETY: plain integer argument, as in C.
        unsafe { strip_pac_impl(addr) }
    }

    fn resolve_dispatch_f(&mut self, name: &str) -> Option<usize> {
        tl_resolve_dispatch_f(name)
    }

    fn host_call(&mut self, fn_addr: usize, args: [i64; 6]) -> i64 {
        // SAFETY: `fn_addr` came from `tl_resolve_dispatch_f` (a resolved
        // libdispatch entry point) and the argument values are the guest
        // registers verbatim, exactly as the C `tl_host_call` sites pass
        // them. Stack pointer/count are null/0 at every GCD site.
        unsafe {
            tl_host_call(
                fn_addr as *mut c_void,
                args[0],
                args[1],
                args[2],
                args[3],
                args[4],
                args[5],
                ptr::null_mut(),
                0,
            )
        }
    }

    fn call_imp_regs(
        &mut self,
        imp: u64,
        recv: u64,
        gp: [u64; 8],
        fp: [u128; 8],
        stack: Option<&[u8]>,
        x8: u64,
    ) -> c_int {
        let mut gp = gp;
        let mut fp = fp;
        let (stack_ptr, stack_len) = match stack {
            Some(bytes) => (bytes.as_ptr() as *mut u8, bytes.len() as c_int),
            None => (ptr::null_mut(), 0),
        };
        // SAFETY: `gp`/`fp` outlive the call; the stack bytes (if any)
        // are borrowed for the call's duration, and `guest_call_imp_regs`
        // only reads the pointed-to arrays for the non-null pointers.
        unsafe {
            guest_call_imp_regs(
                imp,
                recv,
                gp.as_mut_ptr(),
                fp.as_mut_ptr(),
                stack_ptr,
                stack_len,
                x8,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// guest_block_invoke (hostcall.c:1610-1617)
// ---------------------------------------------------------------------------

/// Port of `guest_block_invoke`, with the host operations explicit:
/// `Some(invoke)` iff `block >= BLOCK_MIN_ADDR`, the fault-guarded read
/// at `block + 16` succeeds, and the resulting invoke address is
/// non-zero and passes `in_regions(invoke, 4)`. The checks short-circuit
/// in C's order (an invoke of 0 never reaches `in_regions`), and the
/// address arithmetic wraps exactly as C's `uint64_t` addition does.
pub fn guest_block_invoke_with<H: GcdBlockHost>(host: &mut H, block: u64) -> Option<u64> {
    if block == 0 || block < BLOCK_MIN_ADDR {
        return None;
    }
    let inv = host.safe_rd64(block.wrapping_add(BLOCK_INVOKE_OFFSET))?;
    if inv == 0 || !host.in_regions(inv, BLOCK_INVOKE_PROBE_SIZE) {
        return None;
    }
    Some(inv)
}

/// `guest_block_invoke` against the real host operations.
pub fn guest_block_invoke(block: u64) -> Option<u64> {
    guest_block_invoke_with(&mut RealGcdBlockHost, block)
}

/// True iff `block` passes `guest_block_invoke`; the invoke address
/// itself is discarded, as `binv` is at every C intercept site.
fn is_guest_block<H: GcdBlockHost>(host: &mut H, block: u64) -> bool {
    guest_block_invoke_with(host, block).is_some()
}

// ---------------------------------------------------------------------------
// tl_block_trampoline (hostcall.c:1618-1624)
// ---------------------------------------------------------------------------

/// Port of the body of `tl_block_trampoline`, host operations explicit.
/// `ctx` is the guest block pointer handed to `dispatch_*_f` as its
/// context. A context that no longer resolves to a guest block invoke
/// pointer is silently ignored, as in C; otherwise the guest invoke runs
/// with `gp[0] = block`, zero FP state, no stack bytes and `x8 = 0`, and
/// `guest_call_imp_regs`' result is discarded.
pub fn block_trampoline_with<H: GcdBlockHost>(host: &mut H, ctx: *mut c_void) {
    let block = ctx as usize as u64;
    let inv = match guest_block_invoke_with(host, block) {
        Some(inv) => inv,
        None => return,
    };
    let mut gp = [0u64; 8];
    gp[0] = block;
    let fp = [0u128; 8];
    host.call_imp_regs(inv, block, gp, fp, None, 0);
}

/// Address of [`tl_block_trampoline`], for passing as the work-function
/// argument of a `dispatch_*_f` call (`(uintptr_t)tl_block_trampoline`).
pub fn block_trampoline_addr() -> usize {
    tl_block_trampoline as extern "C" fn(*mut c_void) as usize
}

/// Port of `tl_block_trampoline` (`hostcall.c:1618`): the host work
/// function libdispatch calls with the guest block pointer as context.
/// Exported under its C name so the C and Rust call sites are
/// interchangeable at integration.
#[no_mangle]
pub extern "C" fn tl_block_trampoline(ctx: *mut c_void) {
    block_trampoline_with(&mut RealGcdBlockHost, ctx);
}

// ---------------------------------------------------------------------------
// tl_resolve_dispatch_f (hostcall.c:1625-1633)
// ---------------------------------------------------------------------------

/// One cache slot of the C resolver's `cache[8]`/`names[8]` pair. The
/// name is stored as owned bytes without its NUL (C stores the caller's
/// pointer, which every in-tree caller points at a string literal); the
/// function address is 0 for a cached unresolved name.
struct DispatchFEntry {
    name: Vec<u8>,
    fn_addr: usize,
}

/// The 8-entry lazy-resolution cache of `tl_resolve_dispatch_f` as a
/// value type, so the cache policy can be tested without `dlopen`.
/// Lookup is by name content, insertion happens only below capacity,
/// and a null result is cached exactly like a resolved one.
pub struct DispatchFResolver {
    cache: Vec<DispatchFEntry>,
}

impl DispatchFResolver {
    pub const fn new() -> Self {
        Self { cache: Vec::new() }
    }

    /// Number of cached names (resolved or not); capacity is
    /// [`DISPATCH_F_CACHE_CAP`].
    pub fn cached_names(&self) -> usize {
        self.cache.len()
    }

    /// Cache probe: `Some(None)` is a hit on a name cached as
    /// unresolved, `Some(Some(addr))` a resolved hit, `None` a miss.
    pub fn lookup(&self, name: &str) -> Option<Option<usize>> {
        for entry in &self.cache {
            if entry.name == name.as_bytes() {
                let addr = entry.fn_addr;
                return Some(if addr == 0 { None } else { Some(addr) });
            }
        }
        None
    }

    /// Record a freshly loaded address (0 = unresolved) under `name`,
    /// mirroring the C insert loop: first free slot wins, a hit is
    /// returned unchanged, and past capacity nothing is stored (the
    /// loaded address is still returned, and the next lookup will load
    /// again).
    pub fn insert(&mut self, name: &str, fn_addr: usize) -> Option<usize> {
        if let Some(hit) = self.lookup(name) {
            return hit;
        }
        if self.cache.len() < DISPATCH_F_CACHE_CAP {
            self.cache.push(DispatchFEntry {
                name: name.as_bytes().to_vec(),
                fn_addr,
            });
        }
        if fn_addr == 0 {
            None
        } else {
            Some(fn_addr)
        }
    }

    /// Resolve `name` through the cache, calling `load` exactly once on
    /// a miss (the `dlopen`/`dlsym` sequence lives in the loader).
    pub fn resolve_with(
        &mut self,
        name: &str,
        load: impl FnOnce(&str) -> usize,
    ) -> Option<usize> {
        if let Some(hit) = self.lookup(name) {
            return hit;
        }
        let fn_addr = load(name);
        self.insert(name, fn_addr)
    }
}

impl Default for DispatchFResolver {
    fn default() -> Self {
        Self::new()
    }
}

/// The process-wide resolver cache. C's pair of static arrays has no
/// lock; the `Mutex` only serialises cache access (loading happens
/// outside it in [`tl_resolve_dispatch_f`]) — see the module comment.
static DISPATCH_F_CACHE: Mutex<DispatchFResolver> = Mutex::new(DispatchFResolver::new());

/// One cache-miss load, porting `hostcall.c:1628-1630`: `dlopen`
/// libdispatch (`RTLD_NOW | RTLD_GLOBAL`) on every miss, `dlsym` the
/// name in that handle, and fall back to `dlsym(RTLD_DEFAULT, ...)` when
/// the handle is null or the symbol is missing. Returns 0 when neither
/// yields the symbol, as C's null `void *`.
/// Names must be NUL-free; every in-tree caller passes a string literal.
fn load_dispatch_f(name: &str) -> usize {
    let cname = match CString::new(name) {
        Ok(cname) => cname,
        Err(_) => return 0,
    };
    let mut f = ptr::null_mut::<c_void>();
    // SAFETY: `LIBDISPATCH_PATH` is a NUL-terminated literal; `dlopen`
    // returning null is handled by the fallback, as in C.
    let handle = unsafe {
        dlopen(
            LIBDISPATCH_PATH.as_ptr() as *const c_char,
            RTLD_NOW | RTLD_GLOBAL,
        )
    };
    if !handle.is_null() {
        // SAFETY: `cname` outlives the call; `handle` came from `dlopen`.
        f = unsafe { dlsym(handle, cname.as_ptr()) };
    }
    if f.is_null() {
        // SAFETY: `RTLD_DEFAULT` searches the global symbol table.
        f = unsafe { dlsym(RTLD_DEFAULT, cname.as_ptr()) };
    }
    f as usize
}

/// Port of `tl_resolve_dispatch_f` (`hostcall.c:1625-1633`) against the
/// process-wide cache: a hit (including a cached null) returns without
/// touching the loader; a miss loads outside the lock, then inserts, so
/// concurrent resolvers may load twice but the first insert wins.
pub fn tl_resolve_dispatch_f(name: &str) -> Option<usize> {
    {
        let cache = DISPATCH_F_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(hit) = cache.lookup(name) {
            return hit;
        }
    }
    let fn_addr = load_dispatch_f(name);
    let mut cache = DISPATCH_F_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.insert(name, fn_addr)
}

// ---------------------------------------------------------------------------
// GCD / _Block_* intercepts (hostcall.c:1635-1675)
// ---------------------------------------------------------------------------

/// Whether the GCD block prefix handled the call. `Handled` maps to C's
/// `return` from `host_call_dispatch`; `FallThrough` maps to continuing
/// into the rest of its body (the generic tail in C).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockInterceptOutcome {
    Handled,
    FallThrough,
}

impl BlockInterceptOutcome {
    pub const fn is_handled(self) -> bool {
        matches!(self, BlockInterceptOutcome::Handled)
    }
}

/// The base name of `hostcall.c:1637`: `name` with exactly one leading
/// `_` removed when present (`"_"` becomes `""`, `"__x"` becomes `"_x"`).
pub fn base_name(name: &str) -> &str {
    match name.strip_prefix('_') {
        Some(stripped) => stripped,
        None => name,
    }
}

/// `cpu.pc = strip_pac(cpu.x[30])`, the tail of every handled C arm.
fn return_to_caller<H: GcdBlockHost>(host: &H, cpu: &mut Cpu) {
    cpu.pc = host.strip_pac(cpu.x[30]);
}

/// Port of the GCD/`_Block_*` prefix of `host_call_dispatch`
/// (`hostcall.c:1636-1675`), in C's order and with C's per-arm `x0`/`pc`
/// effects (see the module comment for the preserved quirks). `name` is
/// the import name as C receives it (leading underscore intact). Returns
/// [`BlockInterceptOutcome::Handled`] iff a C arm would have returned;
/// on `FallThrough` neither `cpu` nor the resolver has been touched
/// beyond the guest-block probes of the arms that matched by name.
pub fn try_gcd_block_intercept<H: GcdBlockHost>(
    host: &mut H,
    cpu: &mut Cpu,
    name: &str,
) -> BlockInterceptOutcome {
    use BlockInterceptOutcome::{FallThrough, Handled};

    let bn = base_name(name);

    // _Block_copy: guest passthrough, leak model — x0 already holds the
    // block pointer, so C's `cpu.x[0] = cpu.x[0]` changes nothing.
    if (bn == "_Block_copy" || bn == "Block_copy") && is_guest_block(host, cpu.x[0]) {
        return_to_caller(host, cpu);
        return Handled;
    }

    // _Block_release: guest passthrough — nothing is freed, x0 cleared.
    if (bn == "_Block_release" || bn == "Block_release") && is_guest_block(host, cpu.x[0]) {
        cpu.x[0] = 0;
        return_to_caller(host, cpu);
        return Handled;
    }

    // dispatch_async / dispatch_sync (queue = x0, block = x1): forward to
    // the _f variant with the trampoline; x0 takes the host call's
    // return. Unresolved _f drops the block (handled, x0 = 0, logged).
    if bn == "dispatch_async" || bn == "dispatch_sync" {
        if is_guest_block(host, cpu.x[1]) {
            let fname = if bn == "dispatch_async" {
                DISPATCH_ASYNC_F
            } else {
                DISPATCH_SYNC_F
            };
            match host.resolve_dispatch_f(fname) {
                Some(ff) => {
                    let r = host.host_call(
                        ff,
                        [
                            cpu.x[0] as i64,
                            cpu.x[1] as i64,
                            host.trampoline_addr() as i64,
                            0,
                            0,
                            0,
                        ],
                    );
                    cpu.x[0] = r as u64;
                    return_to_caller(host, cpu);
                    return Handled;
                }
                None => {
                    host.log_dropped_block(bn, fname);
                    cpu.x[0] = 0;
                    return_to_caller(host, cpu);
                    return Handled;
                }
            }
        }
    }

    // dispatch_once (predicate = x0, block = x1): forward to
    // dispatch_once_f, discard the return, and leave x0 holding the
    // predicate pointer. An unresolved _f symbol falls through silently.
    if bn == "dispatch_once" {
        if is_guest_block(host, cpu.x[1]) {
            if let Some(ff) = host.resolve_dispatch_f(DISPATCH_ONCE_F) {
                let _r = host.host_call(
                    ff,
                    [
                        cpu.x[0] as i64,
                        cpu.x[1] as i64,
                        host.trampoline_addr() as i64,
                        0,
                        0,
                        0,
                    ],
                );
                return_to_caller(host, cpu);
                return Handled;
            }
        }
    }

    // dispatch_after (when = x0, queue = x1, block = x2): forward to
    // dispatch_after_f, discard the return, then clear x0. An unresolved
    // _f symbol falls through silently.
    if bn == "dispatch_after" {
        if is_guest_block(host, cpu.x[2]) {
            if let Some(ff) = host.resolve_dispatch_f(DISPATCH_AFTER_F) {
                let _r = host.host_call(
                    ff,
                    [
                        cpu.x[0] as i64,
                        cpu.x[1] as i64,
                        cpu.x[2] as i64,
                        host.trampoline_addr() as i64,
                        0,
                        0,
                    ],
                );
                cpu.x[0] = 0;
                return_to_caller(host, cpu);
                return Handled;
            }
        }
    }

    FallThrough
}

/// [`try_gcd_block_intercept`] against this thread's mirrored `CPU` and
/// the real host operations — the form the `host_call_dispatch` wiring
/// (see TODOs) calls.
pub fn try_gcd_block_intercept_current(name: &str) -> BlockInterceptOutcome {
    CPU.with(|cpu| {
        try_gcd_block_intercept(&mut RealGcdBlockHost, &mut cpu.borrow_mut(), name)
    })
}

// ---------------------------------------------------------------------------
// Tests: intercept logic against a recording fake host. The real
// extern-backed wrappers are not exercised here (they need the C
// objects at link time); they are type-checked as part of the file.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::{HashMap, HashSet};

    /// Sentinel trampoline address the fake reports for itself.
    const FAKE_TRAMPOLINE: usize = 0x7000_0000_0001;
    /// Guest block / invoke addresses used across the tests.
    const BLOCK: u64 = 0x1_0000_1000;
    const INVOKE: u64 = 0x1_0000_2000;
    const QUEUE: u64 = 0x1_0000_3000;
    const PREDICATE: u64 = 0x1_0000_4000;
    /// `x[30]` with PAC-style top bits; the fake's strip_pac masks them.
    const LR_TAGGED: u64 = 0xABCD_0010_0000_5000;
    const LR_STRIPPED: u64 = 0x0010_0000_5000;

    #[derive(Debug, PartialEq)]
    struct ImpCall {
        imp: u64,
        recv: u64,
        gp: [u64; 8],
        fp: [u128; 8],
        stack: Option<Vec<u8>>,
        x8: u64,
    }

    #[derive(Default)]
    struct FakeHost {
        /// Address -> word for successful `safe_rd64`; a missing key faults.
        words: HashMap<u64, u64>,
        /// Addresses passing `in_regions` (any size).
        regions: HashSet<u64>,
        /// Name -> resolved address (0/absent = unresolved).
        resolved: HashMap<String, usize>,
        reads: Vec<u64>,
        region_checks: Vec<(u64, u64)>,
        resolve_calls: Vec<String>,
        host_calls: Vec<(usize, [i64; 6])>,
        imp_calls: Vec<ImpCall>,
        dropped: Vec<(String, String)>,
        host_return: i64,
    }

    impl FakeHost {
        /// A host where `BLOCK` is a valid guest block invoking `INVOKE`.
        fn with_block() -> Self {
            let mut host = FakeHost::default();
            host.words.insert(BLOCK + BLOCK_INVOKE_OFFSET, INVOKE);
            host.regions.insert(INVOKE);
            host
        }
    }

    impl GcdBlockHost for FakeHost {
        fn safe_rd64(&mut self, addr: u64) -> Option<u64> {
            self.reads.push(addr);
            self.words.get(&addr).copied()
        }

        fn in_regions(&mut self, addr: u64, size: u64) -> bool {
            self.region_checks.push((addr, size));
            self.regions.contains(&addr)
        }

        fn strip_pac(&self, addr: u64) -> u64 {
            addr & 0x0000_FFFF_FFFF_FFFF
        }

        fn resolve_dispatch_f(&mut self, name: &str) -> Option<usize> {
            self.resolve_calls.push(name.to_string());
            match self.resolved.get(name).copied() {
                Some(0) | None => None,
                Some(addr) => Some(addr),
            }
        }

        fn host_call(&mut self, fn_addr: usize, args: [i64; 6]) -> i64 {
            self.host_calls.push((fn_addr, args));
            self.host_return
        }

        fn call_imp_regs(
            &mut self,
            imp: u64,
            recv: u64,
            gp: [u64; 8],
            fp: [u128; 8],
            stack: Option<&[u8]>,
            x8: u64,
        ) -> c_int {
            self.imp_calls.push(ImpCall {
                imp,
                recv,
                gp,
                fp,
                stack: stack.map(|bytes| bytes.to_vec()),
                x8,
            });
            1
        }

        fn trampoline_addr(&self) -> usize {
            FAKE_TRAMPOLINE
        }

        fn log_dropped_block(&mut self, bn: &str, fname: &str) {
            self.dropped.push((bn.to_string(), fname.to_string()));
        }
    }

    fn cpu_with(args: [u64; 3]) -> Cpu {
        let mut cpu = Cpu::new();
        cpu.x[0] = args[0];
        cpu.x[1] = args[1];
        cpu.x[2] = args[2];
        cpu.x[30] = LR_TAGGED;
        cpu
    }

    #[test]
    fn invoke_word_lives_at_offset_16() {
        let block = GuestBlock {
            isa: ptr::null(),
            flags: 0,
            reserved: 0,
            invoke: 0,
        };
        let base = &block as *const GuestBlock as usize;
        let at = ptr::addr_of!(block.invoke) as usize;
        assert_eq!(at - base, BLOCK_INVOKE_OFFSET as usize);
        assert_eq!(BLOCK_INVOKE_OFFSET, 16);
    }

    #[test]
    fn guest_block_invoke_rejects_without_reading() {
        let mut host = FakeHost::with_block();
        assert_eq!(guest_block_invoke_with(&mut host, 0), None);
        assert_eq!(guest_block_invoke_with(&mut host, 0xFFFF_FFFF), None);
        assert!(host.reads.is_empty(), "low pointers are never dereferenced");
        assert!(host.region_checks.is_empty());
    }

    #[test]
    fn guest_block_invoke_checks_read_then_region() {
        // Faulting read at block+16.
        let mut host = FakeHost::default();
        assert_eq!(guest_block_invoke_with(&mut host, BLOCK), None);
        assert_eq!(host.reads, vec![BLOCK + 16]);
        assert!(host.region_checks.is_empty());

        // Zero invoke pointer: in_regions is short-circuited away.
        let mut host = FakeHost::default();
        host.words.insert(BLOCK + 16, 0);
        assert_eq!(guest_block_invoke_with(&mut host, BLOCK), None);
        assert!(host.region_checks.is_empty());

        // Invoke outside any guest region: probed with size 4.
        let mut host = FakeHost::default();
        host.words.insert(BLOCK + 16, INVOKE);
        assert_eq!(guest_block_invoke_with(&mut host, BLOCK), None);
        assert_eq!(host.region_checks, vec![(INVOKE, 4)]);

        // Valid block, and the exact minimum address is accepted.
        let mut host = FakeHost::with_block();
        assert_eq!(guest_block_invoke_with(&mut host, BLOCK), Some(INVOKE));
        host.words.insert(BLOCK_MIN_ADDR + 16, INVOKE);
        assert_eq!(
            guest_block_invoke_with(&mut host, BLOCK_MIN_ADDR),
            Some(INVOKE)
        );
    }

    #[test]
    fn trampoline_rereads_invoke_and_calls_with_zeroed_state() {
        let mut host = FakeHost::with_block();
        block_trampoline_with(&mut host, BLOCK as *mut c_void);
        assert_eq!(host.imp_calls.len(), 1);
        let call = &host.imp_calls[0];
        assert_eq!(call.imp, INVOKE);
        assert_eq!(call.recv, BLOCK);
        assert_eq!(call.gp, [BLOCK, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(call.fp, [0u128; 8]);
        assert_eq!(call.stack, None);
        assert_eq!(call.x8, 0);

        // Null / non-guest contexts are silent no-ops.
        let mut host = FakeHost::default();
        block_trampoline_with(&mut host, ptr::null_mut());
        block_trampoline_with(&mut host, BLOCK as *mut c_void);
        assert!(host.imp_calls.is_empty());
    }

    #[test]
    fn base_name_strips_exactly_one_underscore() {
        assert_eq!(base_name("_Block_copy"), "Block_copy");
        assert_eq!(base_name("__Block_copy"), "_Block_copy");
        assert_eq!(base_name("Block_copy"), "Block_copy");
        assert_eq!(base_name("__dispatch_async"), "_dispatch_async");
        assert_eq!(base_name("_"), "");
        assert_eq!(base_name(""), "");
    }

    #[test]
    fn block_copy_guest_is_identity_passthrough() {
        for name in ["_Block_copy", "Block_copy", "__Block_copy"] {
            let mut host = FakeHost::with_block();
            let mut cpu = cpu_with([BLOCK, 0, 0]);
            let out = try_gcd_block_intercept(&mut host, &mut cpu, name);
            assert_eq!(out, BlockInterceptOutcome::Handled, "{name}");
            assert_eq!(cpu.x[0], BLOCK, "block pointer kept stable");
            assert_eq!(cpu.pc, LR_STRIPPED);
            assert!(host.resolve_calls.is_empty() && host.host_calls.is_empty());
        }

        // Non-guest block: fall through completely untouched.
        let mut host = FakeHost::default();
        let mut cpu = cpu_with([0x6000_0000, 0, 0]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "_Block_copy");
        assert_eq!(out, BlockInterceptOutcome::FallThrough);
        assert_eq!(cpu.x[0], 0x6000_0000);
        assert_eq!(cpu.pc, 0);
    }

    #[test]
    fn block_release_guest_clears_x0_without_freeing() {
        let mut host = FakeHost::with_block();
        let mut cpu = cpu_with([BLOCK, 0, 0]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "_Block_release");
        assert_eq!(out, BlockInterceptOutcome::Handled);
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, LR_STRIPPED);

        let mut host = FakeHost::default();
        let mut cpu = cpu_with([0x6000_0000, 0, 0]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "Block_release");
        assert_eq!(out, BlockInterceptOutcome::FallThrough);
        assert_eq!(cpu.x[0], 0x6000_0000);
        assert_eq!(cpu.pc, 0);
    }

    #[test]
    fn dispatch_async_sync_forward_to_f_variants() {
        for (name, fname) in [
            ("dispatch_async", DISPATCH_ASYNC_F),
            ("_dispatch_sync", DISPATCH_SYNC_F),
        ] {
            let mut host = FakeHost::with_block();
            host.resolved.insert(fname.to_string(), 0xAAAA_0000);
            host.host_return = 42;
            let mut cpu = cpu_with([QUEUE, BLOCK, 0]);
            let out = try_gcd_block_intercept(&mut host, &mut cpu, name);
            assert_eq!(out, BlockInterceptOutcome::Handled, "{name}");
            assert_eq!(host.resolve_calls, vec![fname.to_string()]);
            assert_eq!(
                host.host_calls,
                vec![(0xAAAA_0000, [QUEUE as i64, BLOCK as i64, FAKE_TRAMPOLINE as i64, 0, 0, 0])]
            );
            assert_eq!(cpu.x[0], 42, "x0 takes the host call's return");
            assert_eq!(cpu.pc, LR_STRIPPED);
            assert!(host.dropped.is_empty());
        }
    }

    #[test]
    fn dispatch_async_unresolved_f_drops_the_block() {
        let mut host = FakeHost::with_block(); // no resolved entry -> None
        let mut cpu = cpu_with([QUEUE, BLOCK, 0]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "_dispatch_async");
        assert_eq!(out, BlockInterceptOutcome::Handled);
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, LR_STRIPPED);
        assert!(host.host_calls.is_empty(), "host dispatch_async is never called");
        assert_eq!(
            host.dropped,
            vec![("dispatch_async".to_string(), DISPATCH_ASYNC_F.to_string())]
        );
    }

    #[test]
    fn dispatch_once_discards_return_and_keeps_predicate_in_x0() {
        let mut host = FakeHost::with_block();
        host.resolved.insert(DISPATCH_ONCE_F.to_string(), 0xBBBB_0000);
        host.host_return = 7;
        let mut cpu = cpu_with([PREDICATE, BLOCK, 0]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "dispatch_once");
        assert_eq!(out, BlockInterceptOutcome::Handled);
        assert_eq!(
            host.host_calls,
            vec![(0xBBBB_0000, [PREDICATE as i64, BLOCK as i64, FAKE_TRAMPOLINE as i64, 0, 0, 0])]
        );
        assert_eq!(cpu.x[0], PREDICATE, "C never writes x0 on this arm");
        assert_eq!(cpu.pc, LR_STRIPPED);
    }

    #[test]
    fn dispatch_once_after_unresolved_f_fall_through_silently() {
        // dispatch_once: guest block but no dispatch_once_f.
        let mut host = FakeHost::with_block();
        let mut cpu = cpu_with([PREDICATE, BLOCK, 0]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "dispatch_once");
        assert_eq!(out, BlockInterceptOutcome::FallThrough);
        assert_eq!(cpu.x[0], PREDICATE);
        assert_eq!(cpu.pc, 0);
        assert!(host.host_calls.is_empty() && host.dropped.is_empty());

        // dispatch_after: guest block in x2 but no dispatch_after_f.
        let mut host = FakeHost::with_block();
        host.words.insert(BLOCK + BLOCK_INVOKE_OFFSET, INVOKE);
        let mut cpu = cpu_with([0x1234, QUEUE, BLOCK]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "dispatch_after");
        assert_eq!(out, BlockInterceptOutcome::FallThrough);
        assert_eq!(cpu.x[0], 0x1234);
        assert_eq!(cpu.pc, 0);
        assert!(host.host_calls.is_empty() && host.dropped.is_empty());
    }

    #[test]
    fn dispatch_after_forwarded_and_x0_cleared() {
        let mut host = FakeHost::with_block();
        host.resolved.insert(DISPATCH_AFTER_F.to_string(), 0xCCCC_0000);
        let mut cpu = cpu_with([0x1234_5678, QUEUE, BLOCK]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "_dispatch_after");
        assert_eq!(out, BlockInterceptOutcome::Handled);
        assert_eq!(
            host.host_calls,
            vec![(0xCCCC_0000, [0x1234_5678, QUEUE as i64, BLOCK as i64, FAKE_TRAMPOLINE as i64, 0, 0])]
        );
        assert_eq!(cpu.x[0], 0, "C clears x0 after dispatch_after_f");
        assert_eq!(cpu.pc, LR_STRIPPED);
    }

    #[test]
    fn block_argument_position_and_name_matter() {
        // Block in x1 instead of x2: dispatch_after does not fire.
        let mut host = FakeHost::with_block();
        let mut cpu = cpu_with([0x1234, BLOCK, 0x6000_0000]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "dispatch_after");
        assert_eq!(out, BlockInterceptOutcome::FallThrough);
        assert!(host.resolve_calls.is_empty());

        // Doubled underscore: base name keeps one, matches nothing,
        // and no block probe is performed at all.
        let mut host = FakeHost::with_block();
        let mut cpu = cpu_with([QUEUE, BLOCK, 0]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "__dispatch_async");
        assert_eq!(out, BlockInterceptOutcome::FallThrough);
        assert!(host.reads.is_empty() && host.resolve_calls.is_empty());

        // Unrelated import: untouched.
        let mut host = FakeHost::with_block();
        let mut cpu = cpu_with([QUEUE, BLOCK, 0]);
        let out = try_gcd_block_intercept(&mut host, &mut cpu, "printf");
        assert_eq!(out, BlockInterceptOutcome::FallThrough);
        assert!(host.reads.is_empty());
        assert_eq!(cpu.pc, 0);
    }

    #[test]
    fn resolver_caches_hits_nulls_and_stops_at_eight() {
        let mut resolver = DispatchFResolver::new();
        let loads = Cell::new(0usize);

        // Miss loads once; hit does not load again.
        let first = resolver.resolve_with("dispatch_async_f", |_| {
            loads.set(loads.get() + 1);
            0xA000usize
        });
        assert_eq!(first, Some(0xA000));
        let second = resolver.resolve_with("dispatch_async_f", |_| {
            loads.set(loads.get() + 1);
            0xB000usize
        });
        assert_eq!(second, Some(0xA000));
        assert_eq!(loads.get(), 1);

        // A null result is cached too: loaded once, stays unresolved.
        assert_eq!(resolver.resolve_with("dispatch_nope_f", |_| 0), None);
        assert_eq!(resolver.resolve_with("dispatch_nope_f", |_| 0xC000usize), None);
        assert_eq!(loads.get(), 1, "null hit must not reload");

        // Lookup is by content, not by string identity.
        let owned = String::from("dispatch_async_f");
        assert_eq!(resolver.lookup(&owned), Some(Some(0xA000)));

        // Capacity: 8 names total (2 already cached); the 9th distinct
        // name loads every time and is never stored.
        for i in 0..6 {
            let name = format!("extra_{i}_f");
            assert_eq!(resolver.resolve_with(&name, |_| 0xD000usize), Some(0xD000));
        }
        assert_eq!(resolver.cached_names(), DISPATCH_F_CACHE_CAP);
        let extra_loads = Cell::new(0usize);
        for _ in 0..2 {
            assert_eq!(
                resolver.resolve_with("one_too_many_f", |_| {
                    extra_loads.set(extra_loads.get() + 1);
                    0xE000usize
                }),
                Some(0xE000)
            );
        }
        assert_eq!(extra_loads.get(), 2, "past capacity every call reloads");
        assert_eq!(resolver.cached_names(), DISPATCH_F_CACHE_CAP);
    }
}
