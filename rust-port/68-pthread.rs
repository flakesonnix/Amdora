//! Slice 68 — `pthread_create`/`join`/`detach`/`self`/`equal`/`exit`
//! intercepts, the `ThreadCtx` registry, and `guest_thread_entry`.
//!
//! C sources ported:
//! - `src/hostcall.c:220-231` — `ThreadCtx { host, guest_start, arg,
//!   retval, detached, next }`, the intrusive `g_threads` list head,
//!   `g_threads_lock` (`PTHREAD_MUTEX_INITIALIZER`), and
//!   `thread_map_remove_locked` (pointer-to-pointer unlink).
//! - `src/hostcall.c:1839-1850` — `pthread_create` intercept in
//!   `host_call_dispatch`: attr ignored (host defaults), ctx linked at
//!   the head *before* the host create, guest start/arg from `x2`/`x3`,
//!   host handle stored under the lock *after* `pthread_create`
//!   returns, `out_thread` written via `wr_mem` only on success.
//! - `src/hostcall.c:1851-1865` — `pthread_join` intercept: host join
//!   with no TL lock held, retval written to `x1` only on success,
//!   then first-match ctx removed under the lock and `free`d after
//!   unlocking (`free(NULL)` no-op when absent).
//! - `src/hostcall.c:1866-1875` — `pthread_detach` intercept: host
//!   detach, first matching ctx flagged `detached = 1` under the lock
//!   only on success.
//! - `src/hostcall.c:1876` — `pthread_self`: guest gets the raw host
//!   `pthread_self()` bits in `x0`.
//! - `src/hostcall.c:1877` — `pthread_equal`: raw `x0 == x1` compare
//!   (host `pthread_equal` is *not* called).
//! - `src/hostcall.c:1878` — `pthread_exit`: host `pthread_exit(x0)`
//!   mid-dispatch (see TODO 2 — deliberately preserved).
//! - `src/hostcall.c:2195-2218` — `guest_thread_entry`: per-thread
//!   8 MiB guest stack (`mmap`, guard page `mprotect`ed `PROT_NONE`,
//!   whole span `add_region`ed), zeroed `cpu` with `sp` at the
//!   16-aligned top, `pc = guest_start`, `x0 = arg`, `x30 = 0`, entry
//!   via `(void)run_interp()`, full-64-bit `retval` capture *before*
//!   `drain_tlv_dtors()`, detached bookkeeping under the lock,
//!   `munmap`, retval return, ctx `free` iff detached.
//! - `src/tl.h:38,51,55,56-58,61-64,90,92` — `g_trace_imports`,
//!   `add_region`, `wr_mem`, `strip_pac` (`strip_pac_impl`), `Cpu` /
//!   `_Thread_local cpu`, `run_interp`, `guest_thread_entry`,
//!   `drain_tlv_dtors` declarations (defined locally / externed below).
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - Every non-exit intercept ends with the C idiom
//!   `x0 = result; pc = strip_pac(x30)` (`return_to_guest_caller`);
//!   `pthread_exit` restores neither and never returns at all.
//! - `pthread_create` with a null `out_thread` writes nothing; with a
//!   nonzero guest `attr` it traces exactly
//!   `tl-run: pthread_create attr %#llx ignored (host defaults used)`
//!   under `g_trace_imports` and passes a null attr to the host, so
//!   the host thread does *not* run guest code with guest-chosen
//!   stack size/detach state.
//! - Create failure (`rc != 0`): the ctx stays registered with
//!   `host` = whatever the failed call left (initialised null, as in
//!   C) and leaks; `out_thread` is untouched. Join failure likewise
//!   retains the ctx and writes nothing to `x1`.
//! - The registry lock is never held across `pthread_create`,
//!   `pthread_join`, or `pthread_detach` (C lock/unlock pairs are
//!   short and separate, e.g. push and host-store are two sections).
//! - `guest_thread_entry` on `mmap` failure returns null at once:
//!   no drain, no unlink — the ctx leaks in the registry, as in C.
//!   `mprotect` and `munmap` results are ignored, as in C. The
//!   epilogue deliberately does *not* `remove_region_range` the stack
//!   before `munmap` (see TODO 3).
//! - Detached threads are freed by the epilogue; joinable threads by
//!   a successful join. Exactly one of the two frees a ctx in
//!   well-formed use (joining a detached thread fails in the host,
//!   so the join intercept never frees it).
//!
//! Deviations from the C (internal representation only):
//! - D1 registry lock: `std::sync::Mutex` replaces the C
//!   `pthread_mutex_t g_threads_lock`. The registry is used only
//!   inside this slice (no other `src/` file references `g_threads`/
//!   `g_threads_lock`, verified by grep), so no C code takes this
//!   lock. Poisoned locks are recovered (`into_inner`), matching the
//!   C lock's lack of poisoning on the panic-free C paths.
//! - D2 allocation: `Box::into_raw` / `Box::from_raw` replace the
//!   `calloc(1, sizeof(ThreadCtx))` / `free` pair at the same points.
//!   Allocation failure aborts instead of C's null-deref crash.
//! - Minor: the attr trace prints with `{:#x}`; for the nonzero
//!   values the guard admits, that renders exactly like C's `%#llx`.
//!
//! Integration TODOs:
//! 1. Dispatch wiring: at the C position in `host_call_dispatch`
//!    (`hostcall.c:1839-1878`, after the `objc_msgSend` block and
//!    before `readdir`), call `try_handle_pthread(cpu, name)` with
//!    `name` as `&CStr::from_ptr(name)` and `return` when it reports
//!    handled. The `pthread_exit` arm diverges, as C's does.
//! 2. **TODO (agents-next/45):** replace the preserved host
//!    `pthread_exit` with a `pc = 0` unwind to the
//!    `guest_thread_entry` epilogue (`tl_self_ctx`, nested-depth,
//!    `tl_drain_thread_exit`). Until then `pthread_exit` from a guest
//!    thread kills the host thread mid-dispatch: TLS dtors never
//!    drain, the 8 MiB stack + region + (detached) ctx leak, and a
//!    nested `pthread_exit` corrupts its host caller. The join value
//!    accidentally survives via the host exit value — that is the
//!    whole current behaviour and it is kept byte-for-byte here.
//! 3. **TODO (agents-next/45 §5, slice 56 G3):** call
//!    `remove_region_range(stk, stk + total)` before `munmap` in the
//!    epilogue. Preserved omission: today the region entry outlives
//!    the stack mapping.
//! 4. **TODO (agents-next/45 §3.1):** the host-handle publication
//!    race is preserved: `ctx->host` is stored by the creator after
//!    `pthread_create` returns, so a fast thread's registry entry
//!    transiently has a null host. The 45 fix (self ctx from the
//!    entry arg) removes the dependence; not done here.
//! 5. Unify the locally defined `Cpu`/`CPU` with the shared
//!    definitions of slices 01/04/09/54 (C files: `interp.c`
//!    `_Thread_local cpu`). This slice borrows `CPU` only for the
//!    entry setup/capture scopes — never across `run_interp()` or
//!    `drain_tlv_dtors()`, whose guest re-entry borrows it again.
//! 6. Registry storage is Rust-owned here (`G_THREADS` below);
//!    delete the C `g_threads` / `g_threads_lock` definitions at
//!    cutover and keep externs for them out of other slices.
//! 7. `wr_mem`, `add_region`, `strip_pac_impl`, `run_interp`,
//!    `drain_tlv_dtors`, and `g_trace_imports` stay C-owned
//!    (`tl.h`) until their slices land (54: PAC, 56: regions);
//!    merge the declarations then. The lock-free `in_regions` race
//!    inherited via `strip_pac_impl` is slice 54's TODO, not this
//!    slice's to fix.
//! 8. Out of scope (still C, not ported): `pthread_once`
//!    (`hostcall.c:1756`), `pthread_jit_write_protect_np`
//!    (`hostcall.c:1823`), pthread keys, `pthread_cleanup_push/pop`,
//!    cancellation. `try_handle_pthread` returns `false` for them so
//!    they fall through to the existing C chain.

use std::cell::RefCell;
use std::ffi::{c_int, c_void, CStr};
use std::ptr;
use std::sync::{Mutex, MutexGuard};

// ---------------------------------------------------------------------------
// Constants (hostcall.c:2197-2203, <sys/mman.h> on the macOS host)
// ---------------------------------------------------------------------------

/// `guest_thread_entry` usable guest stack: `8 * 1024 * 1024` bytes.
pub const GUEST_STACK_SIZE: usize = 8 * 1024 * 1024;
/// Guard page at the stack base: `mprotect(stk, 0x1000, PROT_NONE)`.
pub const GUARD_PAGE_SIZE: usize = 0x1000;
/// Total mapping handed to `mmap`/`munmap`/`add_region`.
pub const GUEST_STACK_TOTAL: usize = GUEST_STACK_SIZE + GUARD_PAGE_SIZE;

pub const PROT_NONE: c_int = 0;
pub const PROT_READ: c_int = 0x1;
pub const PROT_WRITE: c_int = 0x2;
pub const MAP_PRIVATE: c_int = 0x0002;
#[cfg(target_os = "macos")]
pub const MAP_ANON: c_int = 0x1000;
#[cfg(not(target_os = "macos"))]
pub const MAP_ANON: c_int = 0x20;

/// `MAP_FAILED`: `(void *)-1` (hostcall.c:2199 compares against it).
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

// ---------------------------------------------------------------------------
// pthread types and own extern "C" declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// Darwin `pthread_t`: `struct _opaque_pthread_t *`. The guest sees
/// these bits verbatim (`pthread_self` result, `pthread_create`
/// out-param), so the representation is a raw pointer throughout.
pub type PthreadT = *mut c_void;
/// Host thread start routine passed to `pthread_create`.
pub type PthreadStartRoutine = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

extern "C" {
    pub fn pthread_create(
        thread: *mut PthreadT,
        attr: *const c_void,
        start_routine: PthreadStartRoutine,
        arg: *mut c_void,
    ) -> c_int;
    pub fn pthread_join(thread: PthreadT, retval: *mut *mut c_void) -> c_int;
    pub fn pthread_detach(thread: PthreadT) -> c_int;
    pub fn pthread_self() -> PthreadT;
    /// Noreturn: the preserved C behaviour (hostcall.c:1878, TODO 2).
    pub fn pthread_exit(retval: *mut c_void) -> !;
    // NOTE: host `pthread_equal` is deliberately *not* declared or
    // called — the C intercept compares the raw guest `x0`/`x1`
    // bits (hostcall.c:1877). See `pthread_equal_bits`.

    /// `tl.h:38` trace flag (C-owned until its slice lands).
    pub static mut g_trace_imports: bool;

    /// `tl.h:55` — guest memory write (`wr_mem(addr, v, 8)` below).
    pub fn wr_mem(addr: u64, value: u64, size: c_int);
    /// `tl.h:51` — register the guest stack span as a guest region.
    pub fn add_region(lo: u64, hi: u64);
    /// `tl.h:56-58` — behind the local `strip_pac` wrapper.
    pub fn strip_pac_impl(a: u64) -> u64;
    /// `tl.h:64` — interpreter entry; its `rc` is discarded in C.
    pub fn run_interp() -> c_int;
    /// `tl.h:92` — per-thread TLV destructor drain (epilogue only).
    pub fn drain_tlv_dtors();

    pub fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
    pub fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
}

// ---------------------------------------------------------------------------
// Cpu state, defined locally for this slice (see TODO 5)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`,
/// `v[32][2]` (`V` renamed `v_overflow`, `v` renamed `simd`, as in
/// slice 54). A fresh value is all-zero, matching C's
/// `memset(&cpu, 0, sizeof(cpu))` in `guest_thread_entry`.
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

/// Port of the `tl.h:58` inline: `strip_pac` forwards verbatim to
/// `strip_pac_impl` (conditional 48-bit strip, slice 54).
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    // SAFETY: plain integer in, plain integer out; the C predicate
    // reads the region registry (slice 54 TODO applies).
    unsafe { strip_pac_impl(a) }
}

/// The C dispatch idiom closing every non-exit intercept:
/// `cpu.x[0] = result; cpu.pc = strip_pac(cpu.x[30]); return;`.
fn return_to_guest_caller(cpu: &mut Cpu, retval: u64) {
    cpu.x[0] = retval;
    cpu.pc = strip_pac(cpu.x[30]);
}

/// `g_trace_imports` read at each use, as in C (never cached ahead of
/// the short-circuit `attr &&` test in `pthread_create`).
fn trace_imports_enabled() -> bool {
    // SAFETY: plain C bool read; a stale value only affects a trace.
    unsafe { ptr::addr_of!(g_trace_imports).read() }
}

// ---------------------------------------------------------------------------
// ThreadCtx (hostcall.c:220-225) — field order/layout preserved
// ---------------------------------------------------------------------------

/// `typedef struct ThreadCtx { pthread_t host; uint64_t guest_start,
/// arg, retval; int detached; struct ThreadCtx *next; }`.
///
/// Ownership discipline (mirrors the C `calloc`/`free` points): the
/// box is created in `handle_pthread_create`, linked into
/// `G_THREADS`, and freed exactly once — by a successful
/// `handle_pthread_join` (`registry_take_by_host` + drop) for
/// joinable threads, or by the `guest_thread_entry` epilogue
/// (`registry_remove_if_detached` + drop) for detached ones. On the
/// create-failure and entry-`mmap`-failure paths it stays linked and
/// leaks, exactly as in C.
///
/// Field synchronisation mirrors C: `guest_start`/`arg` are written
/// before publication and read by the entry thread (synchronised by
/// `pthread_create`); `host`/`detached` are touched only under the
/// registry lock; `retval` is written and read by the entry thread
/// itself.
#[repr(C)]
pub struct ThreadCtx {
    pub host: PthreadT,
    pub guest_start: u64,
    pub arg: u64,
    pub retval: u64,
    pub detached: c_int,
    pub next: *mut ThreadCtx,
}
unsafe impl Send for ThreadCtx {}
unsafe impl Sync for ThreadCtx {}

impl ThreadCtx {
    /// Zeroed ctx with `guest_start`/`arg` set (C: `calloc` then the
    /// two field stores at hostcall.c:1843).
    pub fn new(guest_start: u64, arg: u64) -> Self {
        Self {
            host: ptr::null_mut(),
            guest_start,
            arg,
            retval: 0,
            detached: 0,
            next: ptr::null_mut(),
        }
    }
}

// ---------------------------------------------------------------------------
// Registry core over an explicit list head (hostcall.c:226-231)
// ---------------------------------------------------------------------------
//
// The `*_locked` helpers take the head by pointer instead of naming
// the global, so the list logic is exercisable without the C tables
// (cf. slice 56's slice-backed core). Callers must hold the registry
// lock (global wrappers) or otherwise own the list exclusively
// (tests). The C shapes are preserved: head insertion, first-match
// scans from the head, pointer-to-pointer unlink.

/// First node whose `host` equals `host`, else null (C scans at
/// hostcall.c:1859 and :1871).
///
/// # Safety
/// `head` is null or a valid list of live `ThreadCtx` nodes that the
/// caller exclusively accesses (registry lock held).
unsafe fn thread_find_by_host_locked(head: *const ThreadCtx, host: PthreadT) -> *mut ThreadCtx {
    let mut cur = head.cast_mut();
    while !cur.is_null() {
        if unsafe { (*cur).host } == host {
            return cur;
        }
        cur = unsafe { (*cur).next };
    }
    ptr::null_mut()
}

/// Port of `thread_map_remove_locked` (hostcall.c:228-231): unlink
/// `ctx` if present; absent is a no-op.
///
/// # Safety
/// Same contract as `thread_find_by_host_locked`; additionally `ctx`
/// must be a node of this list or absent from it.
unsafe fn thread_map_remove_locked(head: &mut *mut ThreadCtx, ctx: *mut ThreadCtx) {
    let mut link: &mut *mut ThreadCtx = head;
    loop {
        let cur = unsafe { *link };
        if cur.is_null() {
            return;
        }
        if cur == ctx {
            unsafe {
                *link = (*cur).next;
            }
            return;
        }
        link = unsafe { &mut (*cur).next };
    }
}

/// Detach intercept core (hostcall.c:1871): set `detached = 1` on the
/// first host match. Returns whether a node was found.
///
/// # Safety
/// Same contract as `thread_find_by_host_locked`.
unsafe fn thread_mark_detached_locked(head: *mut ThreadCtx, host: PthreadT) -> bool {
    let found = unsafe { thread_find_by_host_locked(head, host) };
    if found.is_null() {
        return false;
    }
    unsafe {
        (*found).detached = 1;
    }
    true
}

/// Epilogue core (hostcall.c:2210-2213): `should_free = ctx->detached`,
/// unlink iff so. Returns `should_free`.
///
/// # Safety
/// Same contract as `thread_find_by_host_locked`; `ctx` must be live.
unsafe fn thread_remove_if_detached_locked(
    head: &mut *mut ThreadCtx,
    ctx: *mut ThreadCtx,
) -> bool {
    let should_free = unsafe { (*ctx).detached != 0 };
    if should_free {
        unsafe {
            thread_map_remove_locked(head, ctx);
        }
    }
    should_free
}

// ---------------------------------------------------------------------------
// Global registry (Rust-owned; see D1/TODO 6)
// ---------------------------------------------------------------------------

/// Head of the intrusive list (C: `static ThreadCtx *g_threads`).
/// Raw pointers are `Send`/`Sync`; every dereference happens under
/// the mutex with the safety contracts above.
unsafe impl Send for ThreadList {}
unsafe impl Sync for ThreadList {}
struct ThreadList(*mut ThreadCtx);

static G_THREADS: Mutex<ThreadList> = Mutex::new(ThreadList(ptr::null_mut()));

/// Lock the registry. Poison recovery matches the C lock, which has
/// no poison state (D1).
fn lock_threads() -> MutexGuard<'static, ThreadList> {
    match G_THREADS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// C hostcall.c:1844: push at the head under the lock. `ctx` is the
/// fresh box from `handle_pthread_create` (not yet published).
fn registry_push_front(ctx: *mut ThreadCtx) {
    let mut guard = lock_threads();
    // SAFETY: `ctx` is a live, unshared fresh allocation; the list
    // nodes are only touched under this lock.
    unsafe {
        (*ctx).next = guard.0;
        guard.0 = ctx;
    }
}

/// C hostcall.c:1847: store the host handle under a fresh lock
/// section, after `pthread_create` has returned (race: TODO 4).
fn registry_set_host(ctx: *mut ThreadCtx, host: PthreadT) {
    let _guard = lock_threads();
    // SAFETY: same discipline as `registry_push_front`; the entry
    // thread never reads `host`.
    unsafe {
        (*ctx).host = host;
    }
}

/// C hostcall.c:1857-1861 as one locked section: find the first host
/// match and unlink it. Returns the node (null if none); the caller
/// drops/frees it after this returns (lock released), as in C.
fn registry_take_by_host(host: PthreadT) -> *mut ThreadCtx {
    let mut guard = lock_threads();
    // SAFETY: list invariant holds under the lock.
    let found = unsafe { thread_find_by_host_locked(guard.0, host) };
    if !found.is_null() {
        // SAFETY: same invariant; `found` is in this list.
        unsafe {
            thread_map_remove_locked(&mut guard.0, found);
        }
    }
    found
}

/// C hostcall.c:1870-1872 locked section, as one call.
fn registry_mark_detached(host: PthreadT) -> bool {
    let guard = lock_threads();
    // SAFETY: list invariant holds under the lock.
    unsafe { thread_mark_detached_locked(guard.0, host) }
}

/// C hostcall.c:2210-2213 locked section, as one call. `ctx` is the
/// dying thread's own context (still linked unless create failed,
/// in which case this entry point is never reached).
fn registry_remove_if_detached(ctx: *mut ThreadCtx) -> bool {
    let mut guard = lock_threads();
    // SAFETY: list invariant holds under the lock; `ctx` is live.
    unsafe { thread_remove_if_detached_locked(&mut guard.0, ctx) }
}

// ---------------------------------------------------------------------------
// pthread_create argument decode (hostcall.c:1840-1843)
// ---------------------------------------------------------------------------

/// Guest operands of a `pthread_create` call, from `x0..x3`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PthreadCreateArgs {
    /// `x0`: guest `pthread_t *` out-param (may be null).
    pub out_thread: u64,
    /// `x1`: guest attr pointer — ignored, as in C.
    pub attr: u64,
    /// `x2`: guest start routine address.
    pub guest_start: u64,
    /// `x3`: guest start-routine argument.
    pub arg: u64,
}

pub fn decode_pthread_create_args(cpu: &Cpu) -> PthreadCreateArgs {
    PthreadCreateArgs {
        out_thread: cpu.x[0],
        attr: cpu.x[1],
        guest_start: cpu.x[2],
        arg: cpu.x[3],
    }
}

// ---------------------------------------------------------------------------
// Intercepts (hostcall.c:1839-1878, in C order)
// ---------------------------------------------------------------------------

/// `pthread_create` (hostcall.c:1839-1850). Attr is ignored (null
/// passed to the host); the ctx is registered before the host
/// create and its `host` stored after, each in its own lock section,
/// exactly as in C. On failure the ctx remains registered (leaked)
/// and `out_thread` is not written.
pub fn handle_pthread_create(cpu: &mut Cpu) {
    let args = decode_pthread_create_args(cpu);
    if args.attr != 0 && trace_imports_enabled() {
        eprintln!(
            "tl-run: pthread_create attr {:#x} ignored (host defaults used)",
            args.attr
        );
    }
    // C: `calloc(1, sizeof(*ctx))` + field stores (D2: Box).
    let ctx: *mut ThreadCtx =
        Box::into_raw(Box::new(ThreadCtx::new(args.guest_start, args.arg)));
    registry_push_front(ctx);
    let mut ht: PthreadT = ptr::null_mut();
    let rc = unsafe {
        pthread_create(
            &mut ht,
            ptr::null(),
            guest_thread_entry,
            ctx.cast::<c_void>(),
        )
    };
    registry_set_host(ctx, ht);
    if rc == 0 && args.out_thread != 0 {
        // SAFETY: guest out-param address; `wr_mem` performs the
        // checked guest write, as in C.
        unsafe {
            wr_mem(args.out_thread, ht as usize as u64, 8);
        }
    }
    return_to_guest_caller(cpu, rc as u64);
}

/// `pthread_join` (hostcall.c:1851-1865). The host join happens with
/// no TL lock held; only on `rc == 0` is the retval written (to `x1`
/// if non-null) and the ctx taken/freed. Any failure leaves the ctx
/// registered and `x1` untouched.
pub fn handle_pthread_join(cpu: &mut Cpu) {
    let ht: PthreadT = cpu.x[0] as usize as *mut c_void;
    let mut retv: *mut c_void = ptr::null_mut();
    let rc = unsafe { pthread_join(ht, &mut retv) };
    if rc == 0 {
        if cpu.x[1] != 0 {
            // SAFETY: guest retval out-param; `wr_mem` checks it.
            unsafe {
                wr_mem(cpu.x[1], retv as usize as u64, 8);
            }
        }
        let found = registry_take_by_host(ht);
        if !found.is_null() {
            // C: `free(found)` after unlocking; `free(NULL)` was a
            // no-op, hence the null check here (D2: Box drop).
            // SAFETY: the join terminated the thread, so its entry
            // released its interest; this box has no other owner.
            unsafe {
                drop(Box::from_raw(found));
            }
        }
    }
    return_to_guest_caller(cpu, rc as u64);
}

/// `pthread_detach` (hostcall.c:1866-1875): host detach first; only
/// on success is the first matching ctx flagged detached.
pub fn handle_pthread_detach(cpu: &mut Cpu) {
    let ht: PthreadT = cpu.x[0] as usize as *mut c_void;
    let rc = unsafe { pthread_detach(ht) };
    if rc == 0 {
        registry_mark_detached(ht);
    }
    return_to_guest_caller(cpu, rc as u64);
}

/// `pthread_self` (hostcall.c:1876): the guest receives the host
/// thread's own `pthread_t` bits.
pub fn handle_pthread_self(cpu: &mut Cpu) {
    // SAFETY: no arguments; the result is an opaque host handle.
    let me = unsafe { pthread_self() };
    return_to_guest_caller(cpu, me as usize as u64);
}

/// The `pthread_equal` intercept's raw compare (hostcall.c:1877):
/// 1 iff the two guest register values are bit-identical. This is
/// deliberately *not* host `pthread_equal` — a PAC-tagged and a
/// stripped form of the same pointer compare unequal here, as in C.
pub fn pthread_equal_bits(t1: u64, t2: u64) -> u64 {
    if t1 == t2 {
        1
    } else {
        0
    }
}

/// `pthread_equal` (hostcall.c:1877).
pub fn handle_pthread_equal(cpu: &mut Cpu) {
    let eq = pthread_equal_bits(cpu.x[0], cpu.x[1]);
    return_to_guest_caller(cpu, eq);
}

/// `pthread_exit` (hostcall.c:1878) — **preserved host-exit
/// behaviour, TODO 2 (agents-next/45).** This calls host
/// `pthread_exit` mid-dispatch and never returns: the guest thread's
/// `run_interp` never re-enters its top-of-loop `pc == 0` break, so
/// `guest_thread_entry`'s epilogue (retval capture, TLV drain,
/// detached unlink/free, stack `munmap`) is skipped entirely.
/// Changing this is agents-next/45's work, not this slice's; do not
/// "fix" it here.
pub fn handle_pthread_exit(cpu: &Cpu) -> ! {
    // SAFETY: `pthread_exit` is noreturn; `x0` is the guest's
    // retval bits, handed to the host joiner verbatim, as in C.
    unsafe { pthread_exit(cpu.x[0] as usize as *mut c_void) }
}

/// Dispatch glue for `host_call_dispatch` (TODO 1): returns `true`
/// iff `name` is one of the six pthread intercepts, in the C
/// if-chain order (create, join, detach, self, equal, exit). The
/// `pthread_exit` arm diverges. Unknown names leave `cpu` untouched.
pub fn try_handle_pthread(cpu: &mut Cpu, name: &CStr) -> bool {
    let name = name.to_bytes();
    if name == b"pthread_create" {
        handle_pthread_create(cpu);
        true
    } else if name == b"pthread_join" {
        handle_pthread_join(cpu);
        true
    } else if name == b"pthread_detach" {
        handle_pthread_detach(cpu);
        true
    } else if name == b"pthread_self" {
        handle_pthread_self(cpu);
        true
    } else if name == b"pthread_equal" {
        handle_pthread_equal(cpu);
        true
    } else if name == b"pthread_exit" {
        handle_pthread_exit(cpu)
    } else {
        false
    }
}

// ---------------------------------------------------------------------------
// guest_thread_entry (hostcall.c:2195-2218)
// ---------------------------------------------------------------------------

/// 16-aligned top of the guest stack span:
/// `(stk + 0x1000 + 8 MiB) & ~15` (hostcall.c:2203), in wrapping
/// `u64` arithmetic as the C cast does.
pub fn guest_stack_top(stack_base: u64) -> u64 {
    (stack_base
        .wrapping_add(GUARD_PAGE_SIZE as u64)
        .wrapping_add(GUEST_STACK_SIZE as u64))
        & !15u64
}

/// Host entry point for every guest thread (`tl.h:90`). Exported
/// under its C name; passed to host `pthread_create` by
/// `handle_pthread_create`.
///
/// # Safety (caller contract, as in C)
/// `arg` must be the heap `ThreadCtx` produced by
/// `handle_pthread_create` (null is UB, exactly as the C deref).
/// The epilogue order is preserved step-for-step: retval capture,
/// TLV drain, detached unlink/free decision under the lock,
/// `munmap`, retval read, conditional drop, return. The missing
/// `remove_region_range` is TODO 3.
#[no_mangle]
pub unsafe extern "C" fn guest_thread_entry(arg: *mut c_void) -> *mut c_void {
    // SAFETY: caller contract above; `ctx` stays live until the
    // conditional drop at the end (registry + this stack).
    let ctx = arg.cast::<ThreadCtx>();
    let stk = unsafe {
        mmap(
            ptr::null_mut(),
            GUEST_STACK_TOTAL,
            PROT_READ | PROT_WRITE,
            MAP_ANON | MAP_PRIVATE,
            -1,
            0,
        )
    };
    if stk == MAP_FAILED {
        // C: `return NULL` — ctx leaks in the registry (preserved).
        return ptr::null_mut();
    }
    // Guard page; result ignored, as in C.
    let _ = unsafe { mprotect(stk, GUARD_PAGE_SIZE, PROT_NONE) };
    // SAFETY: fresh mapping of `GUEST_STACK_TOTAL` bytes.
    unsafe {
        add_region(
            stk as usize as u64,
            stk as usize as u64 + GUEST_STACK_TOTAL as u64,
        );
    }
    CPU.with(|cell| {
        let mut cpu = cell.borrow_mut();
        *cpu = Cpu::new();
        cpu.sp = guest_stack_top(stk as usize as u64);
        // SAFETY: `guest_start`/`arg` were written before the
        // `pthread_create` publication and never mutated since.
        cpu.pc = unsafe { (*ctx).guest_start };
        cpu.x[0] = unsafe { (*ctx).arg };
        cpu.x[30] = 0;
    });
    // `(void)run_interp();` — the truncated byte return is discarded.
    let _ = unsafe { run_interp() };
    CPU.with(|cell| {
        let cpu = cell.borrow();
        // SAFETY: capture-first, full 64 bits, before any drain (and
        // before the borrow ends, so drains may re-borrow `CPU`).
        unsafe {
            (*ctx).retval = cpu.x[0];
        }
    });
    // SAFETY: no `CPU` borrow is held across this call.
    unsafe {
        drain_tlv_dtors();
    }
    let should_free = registry_remove_if_detached(ctx);
    // Result ignored, as in C.
    let _ = unsafe { munmap(stk, GUEST_STACK_TOTAL) };
    let retval = unsafe { (*ctx).retval };
    let rv = retval as usize as *mut c_void;
    if should_free {
        // SAFETY: detached implies no successful join can also drop
        // this box (see ownership note on `ThreadCtx`).
        unsafe {
            drop(Box::from_raw(ctx));
        }
    }
    rv
}

// ---------------------------------------------------------------------------
// Tests: registry core over local lists, arg decode, stack layout.
// Handlers themselves call C-owned collaborators (`wr_mem`,
// `strip_pac_impl`, `run_interp`, ...) and run at integration
// (TODOs 1/7), so they are not exercised here.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ctx(host: usize, guest_start: u64, arg: u64) -> *mut ThreadCtx {
        let ctx = Box::into_raw(Box::new(ThreadCtx::new(guest_start, arg)));
        unsafe {
            (*ctx).host = host as *mut c_void;
        }
        ctx
    }

    /// Push at the head, mirroring `registry_push_front` on a local
    /// head (the global registry is not used in tests: parallel
    /// tests would interleave on it).
    fn push_front(head: &mut *mut ThreadCtx, ctx: *mut ThreadCtx) {
        unsafe {
            (*ctx).next = *head;
            *head = ctx;
        }
    }

    fn hosts(head: *const ThreadCtx) -> Vec<usize> {
        let mut out = Vec::new();
        let mut cur = head.cast_mut();
        while !cur.is_null() {
            let host = unsafe { (*cur).host };
            out.push(host as usize);
            cur = unsafe { (*cur).next };
        }
        out
    }

    fn free_list(head: *mut ThreadCtx) {
        let mut cur = head;
        while !cur.is_null() {
            let next = unsafe { (*cur).next };
            unsafe {
                drop(Box::from_raw(cur));
            }
            cur = next;
        }
    }

    fn reclaim(ctx: *mut ThreadCtx) {
        unsafe {
            drop(Box::from_raw(ctx));
        }
    }

    #[test]
    fn create_args_decode_x0_to_x3() {
        let mut cpu = Cpu::new();
        cpu.x[0] = 0x1000; // out_thread
        cpu.x[1] = 0x2000; // attr
        cpu.x[2] = 0x3000; // guest_start
        cpu.x[3] = 0x4000; // arg
        assert_eq!(
            decode_pthread_create_args(&cpu),
            PthreadCreateArgs {
                out_thread: 0x1000,
                attr: 0x2000,
                guest_start: 0x3000,
                arg: 0x4000,
            }
        );
    }

    #[test]
    fn equal_is_raw_bit_compare_not_host_pthread_equal() {
        assert_eq!(pthread_equal_bits(0x1234, 0x1234), 1);
        assert_eq!(pthread_equal_bits(0, 0), 1);
        // PAC-tagged vs stripped form of one pointer: unequal here.
        assert_eq!(
            pthread_equal_bits(0x0000_0000_0000_1234, 0xABCD_0000_0000_1234),
            0
        );
        assert_eq!(pthread_equal_bits(0, 1), 0);
    }

    #[test]
    fn guest_stack_layout_and_top() {
        assert_eq!(GUEST_STACK_TOTAL, 8 * 1024 * 1024 + 0x1000);
        // Aligned base: top is base + guard + size (already 16-aligned).
        assert_eq!(
            guest_stack_top(0x1_0000_0000),
            0x1_0000_0000 + 0x1000 + 8 * 1024 * 1024
        );
        // Unaligned base: the C `& ~15ULL` floors to 16 bytes.
        assert_eq!(guest_stack_top(0x1003), 0x1000 + 0x1000 + 8 * 1024 * 1024);
        assert_eq!(guest_stack_top(0x1003) % 16, 0);
    }

    #[test]
    fn list_remove_middle_head_and_absent() {
        let a = make_ctx(0xA0, 0, 0);
        let b = make_ctx(0xB0, 0, 0);
        let c = make_ctx(0xC0, 0, 0);
        let mut head: *mut ThreadCtx = ptr::null_mut();
        for node in [a, b, c] {
            push_front(&mut head, node);
        }
        assert_eq!(hosts(head), vec![0xC0, 0xB0, 0xA0]);
        unsafe {
            thread_map_remove_locked(&mut head, b);
        }
        assert_eq!(hosts(head), vec![0xC0, 0xA0]);
        reclaim(b);
        unsafe {
            thread_map_remove_locked(&mut head, c);
        }
        assert_eq!(hosts(head), vec![0xA0]);
        reclaim(c);
        // Absent (never-linked) node: no-op, list unchanged.
        let absent = make_ctx(0xD0, 0, 0);
        unsafe {
            thread_map_remove_locked(&mut head, absent);
        }
        reclaim(absent);
        assert_eq!(hosts(head), vec![0xA0]);
        free_list(head);
    }

    #[test]
    fn find_by_host_returns_first_match() {
        let older = make_ctx(0x1111, 0, 0);
        let newer = make_ctx(0x1111, 0, 0);
        let other = make_ctx(0x2222, 0, 0);
        let mut head: *mut ThreadCtx = ptr::null_mut();
        for node in [older, other, newer] {
            push_front(&mut head, node);
        }
        // Head order: newer, other, older — duplicate host 0x1111
        // resolves to the head-most (newer), as the C scans do.
        let found = unsafe { thread_find_by_host_locked(head, 0x1111 as *mut c_void) };
        assert_eq!(found, newer);
        assert!(unsafe { thread_find_by_host_locked(head, 0x3333 as *mut c_void) }.is_null());
        free_list(head);
    }

    #[test]
    fn mark_detached_first_match_and_remove_if_detached() {
        let older = make_ctx(0x1111, 0, 0);
        let newer = make_ctx(0x1111, 0, 0);
        let mut head: *mut ThreadCtx = ptr::null_mut();
        push_front(&mut head, older);
        push_front(&mut head, newer);

        let marked = unsafe { thread_mark_detached_locked(head, 0x1111 as *mut c_void) };
        assert!(marked);
        assert_eq!(unsafe { (*newer).detached }, 1);
        assert_eq!(unsafe { (*older).detached }, 0);
        assert!(!unsafe { thread_mark_detached_locked(head, 0x9999 as *mut c_void) });

        // Non-detached ctx: not removed.
        assert!(!unsafe { thread_remove_if_detached_locked(&mut head, older) });
        assert_eq!(hosts(head), vec![0x1111, 0x1111]);
        // Detached ctx: removed, should_free true.
        assert!(unsafe { thread_remove_if_detached_locked(&mut head, newer) });
        reclaim(newer);
        assert_eq!(hosts(head), vec![0x1111]);
        // Any nonzero detached value counts (C `int` truthiness).
        unsafe {
            (*older).detached = 7;
        }
        assert!(unsafe { thread_remove_if_detached_locked(&mut head, older) });
        reclaim(older);
        assert!(head.is_null());
    }

    #[test]
    fn unknown_pthread_name_is_not_dispatched() {
        let mut cpu = Cpu::new();
        cpu.x[0] = 7;
        cpu.pc = 0x1000;
        let name = CStr::from_bytes_with_nul(b"pthread_kill\0").unwrap();
        assert!(!try_handle_pthread(&mut cpu, name));
        assert_eq!(cpu.x[0], 7);
        assert_eq!(cpu.pc, 0x1000);
    }
}
