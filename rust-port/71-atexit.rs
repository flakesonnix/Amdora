//! Slice 71: guest `atexit` / `__cxa_atexit` / `__cxa_finalize` /
//! `exit` / `_exit` handling — the guest cleanup-handler list and the
//! handler stack used to run guest functions from host code.
//!
//! C sources ported:
//! - `src/hostcall.c:1390-1398` — `AtexitNode { fn, arg, dso, next }`,
//!   the global `g_atexit_list`, `g_atexit_lock`
//!   (`PTHREAD_MUTEX_INITIALIZER`), and `atexit_push`: allocate and fill
//!   the node *before* taking the lock, then link it at the head
//!   (LIFO). Header comment at :1390 is the invariant: guest functions
//!   are never registered with the host.
//! - `src/hostcall.c:1394,1399-1405` — the thread-local
//!   `g_handler_stack` and `ensure_handler_stack`: lazily `mmap` an
//!   8 MiB `PROT_READ|PROT_WRITE`, `MAP_ANON|MAP_PRIVATE` stack per
//!   thread, `add_region` it on success.
//! - `src/hostcall.c:1406-1416` — `run_guest_fn2(fn, a0, a1)`: save the
//!   whole `Cpu`, zero it, run the guest function on the handler
//!   stack (`sp` = 16-byte-aligned stack top, `x[0]=a0`, `x[1]=a1`,
//!   `x[30]=0`), return `(int64_t)x[0]`, restore `Cpu`. Stack failure
//!   returns 0 without touching `Cpu` or running anything.
//! - `src/hostcall.c:1417` — `run_guest_handler(fn, arg)`, implemented
//!   as `run_guest_fn2(fn, arg, 0)` with the result discarded. (Shared
//!   with `pthread_once` at :1767 and `drain_tlv_dtors` at :1469-1474;
//!   those callers are not part of this slice.)
//! - `src/hostcall.c:1418-1432` — `drain_atexit_filtered(dso_filter)`:
//!   repeatedly, under the lock, unlink the first node (from the head)
//!   matching the filter, unlock, *then* run it, then free it.
//!   `dso_filter == 0` matches every node (all DSOs, including plain
//!   `atexit` nodes with `dso == 0`); a non-zero filter matches only
//!   `dso == filter`, skipping and preserving the rest in order.
//! - `src/hostcall.c:1826-1835` — the intercepts inside
//!   `host_call_dispatch`:
//!   - `atexit`: push `(x0, 0, 0)`, `x0 = 0`, `pc = strip_pac(x30)`.
//!   - `__cxa_atexit`: push `(x0, x1, x2)`, `x0 = 0`, return likewise.
//!   - `__cxa_finalize`: `drain_atexit_filtered(x0)`, `x0 = 0`, return.
//!   - `exit`: `code = (int)(int32_t)x0`, drain *all*, `fflush(NULL)`,
//!     `_exit(code)` — never returns, never restores `pc`.
//!   - `_exit` / `_Exit`: `_exit((int)(int32_t)x0)` immediately — no
//!     drain, no flush. Never returns.
//! - `src/tl.h:61-64` — `Cpu` layout, the `_Thread_local cpu` extern,
//!   `run_interp`; `tl.h:56-58` — `strip_pac` (via `strip_pac_impl`);
//!   `tl.h:89-92` — `run_guest_fn2` / `drain_atexit_filtered` decls.
//!   `add_region` (`src/memory.c:31`, `tl.h:51`) is referenced only.
//! - Caller context only (not ported): `src/main.c:190` — on normal
//!   entry return (`rc >= 0 && cpu.pc == 0`) main drains all atexit
//!   handlers, then the TLV destructors, in that order.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - Guest handlers are NEVER passed to the host `atexit` /
//!   `__cxa_atexit`. They live only in this list and run only through
//!   `run_guest_fn2` on the interpreter. There is deliberately no
//!   declaration of, or call to, the libc registration functions here;
//!   the names `"atexit"` etc. below are guest import strings, matched
//!   verbatim exactly as the C `strcmp(name, ...)` arms match them.
//! - LIFO: registration pushes at the head; draining takes the
//!   newest matching node first. Non-matching nodes keep their
//!   relative order and stay registered.
//! - The lock is released before each handler runs, and the scan
//!   restarts at the head for every node. A handler that registers a
//!   new `atexit` (or a concurrent thread that does) therefore has
//!   that node considered by the *same* drain loop, newest-first —
//!   including `exit`'s drain-all. Handlers are run strictly one at
//!   a time, in drain order, and each node is removed before its
//!   handler runs (a handler cannot be drained twice).
//! - `dso_filter == 0` is the drain-all sentinel, not a DSO handle:
//!   `__cxa_finalize(0)` drains everything, and plain-`atexit` nodes
//!   (`dso == 0`) are matched by drain-all but by no non-zero filter.
//! - Register/finalize intercepts always report success: `x0 = 0`
//!   unconditionally (C ignores the unchecked `malloc` in
//!   `atexit_push`; see TODO 5) and return via `strip_pac(x30)`.
//! - `exit` ordering is drain, then `fflush(NULL)`, then libc
//!   `_exit(code)` with `code` truncated through `int32_t` first.
//!   `fflush` runs after the handlers, so handler output is flushed.
//!   The libc `_exit` is used directly (not `process::exit`, which
//!   would run host C `atexit` handlers via libc `exit`) — and the
//!   `_exit`/`_Exit` guest path flushes nothing and runs nothing.
//! - `run_guest_fn2` zeroes the whole `Cpu` (not just argument
//!   registers), sets `sp` to the 16-byte-aligned handler-stack top,
//!   `pc = fn` *unstripped* (exactly as passed), `x30 = 0` (no return
//!   address: the interpreter stops on `pc == 0`), discards
//!   `run_interp`'s return code, and restores the saved `Cpu` whole.
//!   A failed stack allocation returns 0 and runs nothing; the drain
//!   loop still drops the node and moves on.
//! - The handler stack is allocated once per thread and never freed
//!   (C leaks it at thread exit). Nested `run_guest_fn2` calls on the
//!   same thread reuse the same stack top; only `Cpu` is save/restored
//!   per nesting level, exactly as in C (see TODO 4).
//! - QUIRK preserved: on `mmap` failure C stores the `MAP_FAILED`
//!   sentinel in `g_handler_stack`, so the next `ensure_handler_stack`
//!   sees a non-null slot and reports success. `ensure_handler_stack`
//!   below stores the raw result the same way (see TODO 3).
//!
//! Integration TODOs:
//! 1. Single owner for the list: when this slice lands, delete
//!    `AtexitNode`/`g_atexit_list`/`g_atexit_lock`/`atexit_push`/
//!    `ensure_handler_stack`/`run_guest_fn2`/`run_guest_handler`/
//!    `drain_atexit_filtered` from `hostcall.c:1390-1432`. The Rust
//!    `G_ATEXIT_LIST` (`std::sync::Mutex`, this file) replaces the C
//!    list + `pthread_mutex_t`; do not run C and Rust lists side by
//!    side. `drain_atexit_filtered` and `run_guest_fn2` keep their C
//!    names/ABIs (`#[no_mangle]`, `tl.h:89-92`) so `main.c:190` and
//!    other callers keep linking.
//! 2. Wire `try_handle_atexit_intercepts` into `host_call_dispatch`
//!    at the C position (`hostcall.c:1826-1835`: after
//!    `pthread_jit_write_protect_np`, before the `objc_msgSend`
//!    arm), passing the dispatch `name` argument verbatim. Note the
//!    C arms compare the raw `name`, unlike the Block arms above
//!    them which use the underscore-stripped `bn` — preserve that
//!    distinction and verify what `import_name_for_pc` returns
//!    (`interp.c:76-90`) before changing it.
//! 3. Decide the `MAP_FAILED` poisoning quirk: C stores the sentinel
//!    and then treats the stack as present forever. This port keeps
//!    that behaviour; at integration either keep it knowingly or
//!    make failure retryable (store only on success) as a deliberate,
//!    documented deviation. Success-path behaviour is identical.
//! 4. Handler-stack lifetime/reuse: per-thread 8 MiB `mmap`, never
//!    unmapped (leaks per thread that runs a guest handler), and
//!    nested `run_guest_fn2` reuses the same top. Deciding on
//!    teardown or an offset/depth guard is a separate slice; the
//!    `Cpu` save/restore nesting itself is faithful.
//! 5. Allocation failure: C's `atexit_push` does not check `malloc`
//!    (null deref on OOM) and the guest still gets `x0 = 0` (real
//!    `atexit` returns non-zero on failure — C does not). Here the
//!    node value is built before the lock, as in C, but the `Vec`
//!    may allocate under the lock and Rust allocation failure aborts
//!    rather than dereferencing null. Observable success-path
//!    behaviour (guest sees 0) is preserved; no ENOMEM is reported.
//! 6. Merge the locally defined `Cpu`, the `cpu` extern, `run_interp`,
//!    `strip_pac`/`strip_pac_impl` and `add_region` with slices
//!    01/54/56. Note `cpu` is `_Thread_local` in C (`tl.h:62`); this
//!    slice accesses it through the extern on the calling thread —
//!    `run_guest_fn2` must be called on the thread that owns `cpu`.
//! 7. Lock poisoning: `std::sync::Mutex` poisons if a thread panics
//!    while holding it; `lock_atexit_list` recovers the inner list
//!    (`into_inner`), mirroring C's infallible pthread mutex for the
//!    push/pop critical sections (which do not run guest code). The
//!    guard is never held across a handler run, so guest-side faults
//!    handled by the interpreter cannot poison via this lock.
//! 8. Not ported here: the `main.c:190` normal-return drain sequence
//!    (`drain_atexit_filtered(0)` then `drain_tlv_dtors()`) and the
//!    other `run_guest_handler` callers (`pthread_once`,
//!    `drain_tlv_dtors`) — they keep calling the C-ABI functions
//!    above. Also not ported: any `errno`/ENOMEM reporting, a
//!    registration cap, deduplication, or stripping PAC from `fn` on
//!    registration (C stores the register values verbatim).

use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::{Mutex, MutexGuard};

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// Handler-stack size from C's `ssz = 8*1024*1024` (`hostcall.c:1401`).
pub const HANDLER_STACK_SIZE: usize = 8 * 1024 * 1024;

/// `sys/mman.h` constants on macOS, as used by C's `mmap(NULL, ssz,
/// PROT_READ|PROT_WRITE, MAP_ANON|MAP_PRIVATE, -1, 0)`.
const PROT_READ: c_int = 0x1;
const PROT_WRITE: c_int = 0x2;
const MAP_PRIVATE: c_int = 0x0002;
const MAP_ANON: c_int = 0x1000;

#[allow(non_upper_case_globals)]
extern "C" {
    /// `_Thread_local Cpu cpu` (`tl.h:62`, defined in interp.c).
    /// Accessed only on its owning thread (see TODO 6).
    static mut cpu: Cpu;
    /// `int run_interp(void)` (`tl.h:64`).
    fn run_interp() -> c_int;
    /// `uint64_t strip_pac_impl(uint64_t)` (`tl.h:57`); the `tl.h:58`
    /// inline wrapper is `strip_pac` below.
    fn strip_pac_impl(a: u64) -> u64;
    /// `void add_region(uint64_t lo, uint64_t hi)` (`memory.c:31`).
    fn add_region(lo: u64, hi: u64);
    /// libc `mmap`. `offset` is `off_t` (i64 on LP64 macOS).
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    /// libc `fflush(NULL)` flushes all open streams; NULL stream here.
    fn fflush(stream: *mut c_void) -> c_int;
    /// libc `_exit(status)`: terminates immediately, no host atexit
    /// handlers, no stdio flush. Used for the guest `exit` tail too,
    /// exactly as C does (`hostcall.c:1833,1835`).
    fn _exit(status: c_int) -> !;
}

/// Port of the `tl.h:58` inline: `strip_pac` forwards to
/// `strip_pac_impl`. Merge with slice 54 at integration (TODO 6).
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    // SAFETY: plain integer argument, as in C.
    unsafe { strip_pac_impl(a) }
}

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODO 6)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (`V` renamed `v_overflow`, the C `v[32][2]` renamed `simd`).
/// A fresh value is all-zero, matching C's `memset(&cpu, 0, ...)` in
/// `run_guest_fn2` and the zero-initialised C thread-local.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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

// ---------------------------------------------------------------------------
// The atexit list core (hostcall.c:1391-1398, 1418-1432)
// ---------------------------------------------------------------------------

/// One registered guest cleanup handler. Mirrors the payload of C's
/// `AtexitNode` (`{ fn, arg, dso }`); C's `next` link is the list's
/// ordering here (see `AtexitList`), not a field of the record.
/// `func` is the guest code address stored verbatim from `x0`
/// (never PAC-stripped, never validated), `arg` is the `__cxa_atexit`
/// argument (`x1`, or 0 for plain `atexit`), and `dso` is the
/// `__cxa_atexit` DSO handle (`x2`, or 0 for plain `atexit`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtexitNode {
    pub func: u64,
    pub arg: u64,
    pub dso: u64,
}

impl AtexitNode {
    pub const fn new(func: u64, arg: u64, dso: u64) -> Self {
        Self { func, arg, dso }
    }

    /// C's filter predicate (`hostcall.c:1424`): a zero filter is the
    /// drain-all sentinel and matches every node; any other filter
    /// matches only nodes whose `dso` equals it. In particular a
    /// plain-`atexit` node (`dso == 0`) matches drain-all only.
    pub const fn matches_filter(&self, dso_filter: u64) -> bool {
        dso_filter == 0 || self.dso == dso_filter
    }
}

/// The LIFO guest-handler list under its lock, without the lock:
/// safe core logic over a plain vector. `nodes[0]` is the oldest
/// registration and `nodes.last()` is the head (newest), mirroring
/// C's push-at-head singly-linked list. The global binding below
/// guards one of these with a `Mutex` and drops the guard before
/// running any handler, exactly like C.
///
/// C needed a heap node per registration plus an explicit `free`
/// after the handler ran; here the popped value is owned by the
/// drain loop and dropped after the run, which is the same lifetime.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AtexitList {
    nodes: Vec<AtexitNode>,
}

impl AtexitList {
    pub const fn new() -> Self {
        Self { nodes: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Registrations oldest-to-newest (head last).
    pub fn nodes(&self) -> &[AtexitNode] {
        &self.nodes
    }

    /// Link `node` at the head (`atexit_push`'s locked step,
    /// `hostcall.c:1397`). Callers build the node before locking,
    /// as C builds/fills its heap node before the lock.
    pub fn push(&mut self, node: AtexitNode) {
        self.nodes.push(node);
    }

    /// Convenience for the intercepts: register `(func, arg, dso)`.
    pub fn push_registration(&mut self, func: u64, arg: u64, dso: u64) {
        self.push(AtexitNode::new(func, arg, dso));
    }

    /// Unlink and return the first node, scanning from the head
    /// (newest first), whose `dso` matches `dso_filter`
    /// (`matches_filter`); `None` when nothing matches. Remaining
    /// nodes keep their relative order. This is the locked step of
    /// `drain_atexit_filtered` (`hostcall.c:1422-1427`).
    pub fn pop_next_matching(&mut self, dso_filter: u64) -> Option<AtexitNode> {
        let idx = self.nodes.iter().rposition(|n| n.matches_filter(dso_filter))?;
        Some(self.nodes.remove(idx))
    }

    /// Drain matching nodes newest-first, running `run(func, arg)`
    /// for each, until none match; returns how many ran.
    ///
    /// NOTE on re-entrancy: the scan restarts from the head after
    /// every handler, as in C — but `run` here cannot register into
    /// *this* borrowed list. The global drain loop below gets that
    /// behaviour by re-locking per node with no guard (and no
    /// borrow) held across `run`; this core form is for logic that
    /// already owns the list (and for tests).
    pub fn drain_filtered(
        &mut self,
        dso_filter: u64,
        mut run: impl FnMut(u64, u64),
    ) -> usize {
        let mut drained = 0;
        while let Some(node) = self.pop_next_matching(dso_filter) {
            run(node.func, node.arg);
            drained += 1;
        }
        drained
    }
}

// ---------------------------------------------------------------------------
// Global binding: the list under its lock (hostcall.c:1392-1393)
// ---------------------------------------------------------------------------

/// The one guest-handler list. Replaces C's
/// `g_atexit_list` + `g_atexit_lock` (`hostcall.c:1392-1393`);
/// see TODO 1 (exactly one owner at integration).
static G_ATEXIT_LIST: Mutex<AtexitList> = Mutex::new(AtexitList::new());

/// Lock the global list. Poison is recovered (`into_inner`): C's
/// pthread mutex has no poisoning concept and its critical sections
/// (link at head / unlink first match) cannot fail, so a poisoned
/// Rust mutex — only reachable if host code panicked mid-push/pop —
/// must not wedge guest cleanup. See TODO 7.
fn lock_atexit_list() -> MutexGuard<'static, AtexitList> {
    G_ATEXIT_LIST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Port of `atexit_push` (`hostcall.c:1395-1398`, C `static`): build
/// the node first, then link it at the head under the lock. No host
/// registration of any kind happens here (see slice header).
pub fn atexit_push(func: u64, arg: u64, dso: u64) {
    let node = AtexitNode::new(func, arg, dso);
    lock_atexit_list().push(node);
}

/// Number of currently registered guest handlers (diagnostics).
pub fn atexit_len() -> usize {
    lock_atexit_list().len()
}

/// Drain loop over the global list with an injectable handler
/// runner — the shape of `drain_atexit_filtered`
/// (`hostcall.c:1418-1432`): lock, unlink the first matching node,
/// unlock, run it, repeat until nothing matches. The guard is
/// scoped to the unlink only, so a handler (or another thread) may
/// register new handlers while a drain is in progress; the next
/// scan starts again at the (possibly new) head. Returns the number
/// of handlers run.
fn drain_atexit_filtered_with(dso_filter: u64, mut run: impl FnMut(u64, u64)) -> usize {
    let mut drained = 0;
    loop {
        // Explicit block: the guard drops at `}` — before `run`.
        let node = {
            let mut list = lock_atexit_list();
            list.pop_next_matching(dso_filter)
        };
        let Some(node) = node else { break };
        run(node.func, node.arg);
        drained += 1;
        // `node` is dropped here, after its handler ran — C's
        // `free(node)` at `hostcall.c:1430`.
    }
    drained
}

/// Port of `drain_atexit_filtered` (`hostcall.c:1418`, `tl.h:91`):
/// run every matching guest handler (newest first, unregistered
/// before it runs), leaving non-matching registrations in place.
/// Keeps the C ABI so `main.c:190` links unchanged (TODO 1).
#[no_mangle]
pub extern "C" fn drain_atexit_filtered(dso_filter: u64) {
    drain_atexit_filtered_with(dso_filter, run_guest_handler);
}

// ---------------------------------------------------------------------------
// Handler stack and guest-function invocation (hostcall.c:1394,1399-1417)
// ---------------------------------------------------------------------------

thread_local! {
    /// Mirrors `_Thread_local unsigned char *g_handler_stack = NULL`
    /// (`hostcall.c:1394`): lazily `mmap`ed once per thread, never
    /// freed or unmapped.
    static G_HANDLER_STACK: Cell<*mut u8> = Cell::new(ptr::null_mut());
}

/// 16-byte-aligned stack top: `((base + 8MiB) & ~15)` as in C
/// (`hostcall.c:1410`). Wrapping mirrors the C `uintptr_t` arithmetic
/// even for the poisoned `MAP_FAILED` base of the preserved quirk.
pub fn handler_stack_top(base: *mut u8) -> u64 {
    (base as usize as u64).wrapping_add(HANDLER_STACK_SIZE as u64) & !15
}

/// Port of `ensure_handler_stack` (`hostcall.c:1399-1405`): on first
/// use, `mmap` the 8 MiB anonymous private stack and register it
/// with `add_region`; later calls on the same thread succeed
/// immediately. Returns false only on the call that actually
/// attempts `mmap` and fails.
///
/// QUIRK preserved (see slice header / TODO 3): the raw `mmap`
/// result is stored even when it is `MAP_FAILED`, so a failed first
/// attempt makes every later call report success with the sentinel
/// as the base — exactly C's non-null check on `g_handler_stack`.
pub fn ensure_handler_stack() -> bool {
    G_HANDLER_STACK.with(|slot| {
        if !slot.get().is_null() {
            return true;
        }
        // SAFETY: constant arguments, as in C; on success the result
        // is a valid 8 MiB read/write mapping, on failure MAP_FAILED.
        let p = unsafe {
            mmap(
                ptr::null_mut(),
                HANDLER_STACK_SIZE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANON,
                -1,
                0,
            )
        };
        slot.set(p as *mut u8);
        let map_failed = usize::MAX as *mut c_void;
        if p != map_failed {
            // SAFETY: `p` is the freshly mapped region of exactly
            // HANDLER_STACK_SIZE bytes.
            unsafe {
                add_region(
                    p as usize as u64,
                    (p as usize as u64).wrapping_add(HANDLER_STACK_SIZE as u64),
                )
            };
            true
        } else {
            false
        }
    })
}

/// Core of `run_guest_fn2` with the stack and interpreter call as
/// parameters, so the save/zero/restore discipline can be exercised
/// without the C interpreter: `handler_stack` is the ensured stack
/// base (`None` = allocation failed), `interp` runs the guest
/// function against the prepared `cpu`.
///
/// C steps (`hostcall.c:1407-1415`): fail → return 0 with `cpu`
/// untouched; otherwise save `cpu`, zero it, set the aligned stack
/// top, `pc = func`, `x0 = a0`, `x1 = a1`, `x30 = 0`, run, take
/// `(int64_t)x0`, restore the saved `cpu`.
pub fn run_guest_fn2_with<F: FnOnce(&mut Cpu)>(
    cx: &mut Cpu,
    func: u64,
    a0: u64,
    a1: u64,
    handler_stack: Option<*mut u8>,
    interp: F,
) -> i64 {
    let Some(base) = handler_stack else {
        return 0;
    };
    let saved = *cx;
    *cx = Cpu::new();
    cx.sp = handler_stack_top(base);
    cx.pc = func;
    cx.x[0] = a0;
    cx.x[1] = a1;
    cx.x[30] = 0;
    interp(cx);
    let r = cx.x[0] as i64;
    *cx = saved;
    r
}

/// Port of `run_guest_fn2` (`hostcall.c:1406-1416`, `tl.h:89`): run
/// one guest function with two arguments on this thread's handler
/// stack and return its `x0` sign-extended from 64 bits. Keeps the
/// C ABI (TODO 1). Must be called on the thread owning `cpu`
/// (TODO 6); nesting on that thread is supported by the
/// save/restore exactly as in C (same stack top reused, TODO 4).
#[no_mangle]
pub extern "C" fn run_guest_fn2(func: u64, a0: u64, a1: u64) -> i64 {
    if !ensure_handler_stack() {
        return 0;
    }
    let base = G_HANDLER_STACK.with(|slot| slot.get());
    // SAFETY: `cpu` is this thread's C thread-local; we are on that
    // thread and the interpreter (`run_interp`) operates on the same
    // object. The closure ignores the passed reference because the
    // C interpreter works on the global directly, as in C.
    unsafe {
        run_guest_fn2_with(
            &mut *ptr::addr_of_mut!(cpu),
            func,
            a0,
            a1,
            Some(base),
            |_| {
                // SAFETY: the C interpreter operates on this
                // thread's `cpu`, prepared above.
                let _ = unsafe { run_interp() };
            },
        )
    }
}

/// Port of `run_guest_handler` (`hostcall.c:1417`, C `static`):
/// run a guest cleanup/constructor-style handler with one argument;
/// the guest return value is discarded.
pub fn run_guest_handler(func: u64, arg: u64) {
    let _ = run_guest_fn2(func, arg, 0);
}

// ---------------------------------------------------------------------------
// Import intercepts (hostcall.c:1826-1835)
// ---------------------------------------------------------------------------

/// Guest exit code as C computes it: `(int)(int32_t)cpu.x[0]` —
/// truncate the 64-bit register through 32 bits first.
pub fn guest_exit_code(cx: &Cpu) -> i32 {
    cx.x[0] as u32 as i32
}

/// What one of the five intercepts below does, decided purely from
/// the import name and registers. `Exit`/`ImmediateExit` diverge
/// (the process dies) when applied; see `try_handle_atexit_intercepts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtexitAction {
    /// Not one of `atexit`, `__cxa_atexit`, `__cxa_finalize`,
    /// `exit`, `_exit`, `_Exit`: fall through to generic dispatch.
    NotIntercepted,
    /// Register `(func, arg, dso)`; guest sees `x0 = 0`.
    /// `atexit` registers `(x0, 0, 0)`; `__cxa_atexit` `(x0, x1, x2)`.
    Register { func: u64, arg: u64, dso: u64 },
    /// Drain handlers for DSO `x0` (0 = all); guest sees `x0 = 0`.
    Finalize { dso: u64 },
    /// Drain all, `fflush(NULL)`, `_exit(code)`. Never returns.
    Exit { code: i32 },
    /// `_exit(code)` at once: no drain, no flush. Never returns.
    ImmediateExit { code: i32 },
}

/// The name/register decision of `hostcall.c:1826-1835`, verbatim:
/// exact `strcmp` matches on the dispatch `name` as passed (see
/// TODO 2 on raw `name` vs the underscore-stripped `bn`).
pub fn atexit_action_for(name: &str, cx: &Cpu) -> AtexitAction {
    match name {
        "atexit" => AtexitAction::Register {
            func: cx.x[0],
            arg: 0,
            dso: 0,
        },
        "__cxa_atexit" => AtexitAction::Register {
            func: cx.x[0],
            arg: cx.x[1],
            dso: cx.x[2],
        },
        "__cxa_finalize" => AtexitAction::Finalize { dso: cx.x[0] },
        "exit" => AtexitAction::Exit {
            code: guest_exit_code(cx),
        },
        "_exit" | "_Exit" => AtexitAction::ImmediateExit {
            code: guest_exit_code(cx),
        },
        _ => AtexitAction::NotIntercepted,
    }
}

/// Apply `atexit_action_for` to the global list and `cpu`, at the C
/// call site in `host_call_dispatch`. Returns `true` when the import
/// was consumed (C's `return` after setting `x0 = 0` and
/// `pc = strip_pac(x30)`), `false` to fall through to generic host
/// dispatch. The `exit`/`_exit`/`_Exit` actions never return: they
/// end in libc `_exit`, exactly as C (`hostcall.c:1829-1835`).
pub fn try_handle_atexit_intercepts(name: &str, cx: &mut Cpu) -> bool {
    match atexit_action_for(name, cx) {
        AtexitAction::NotIntercepted => false,
        AtexitAction::Register { func, arg, dso } => {
            atexit_push(func, arg, dso);
            cx.x[0] = 0;
            cx.pc = strip_pac(cx.x[30]);
            true
        }
        AtexitAction::Finalize { dso } => {
            drain_atexit_filtered(dso);
            cx.x[0] = 0;
            cx.pc = strip_pac(cx.x[30]);
            true
        }
        AtexitAction::Exit { code } => {
            drain_atexit_filtered(0);
            // SAFETY: NULL stream means "flush all open streams",
            // as in C's `fflush(NULL)` (`hostcall.c:1832`).
            unsafe {
                fflush(ptr::null_mut());
            }
            // SAFETY: never returns, as in C. Deliberately libc
            // `_exit`, not `process::exit` (which would run host
            // C atexit handlers through libc `exit`).
            unsafe { _exit(code) }
        }
        AtexitAction::ImmediateExit { code } => {
            // SAFETY: never returns, as in C — no drain, no flush
            // (`hostcall.c:1835`).
            unsafe { _exit(code) }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests: core list/drain/intercept decisions and the guest-call core.
// The global drain test is serialized (static list); the libc
// `_exit` arms and the real interpreter path are not exercised here
// (they would kill the test process / need the C objects).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell as StdCell;

    fn node(func: u64, arg: u64, dso: u64) -> AtexitNode {
        AtexitNode::new(func, arg, dso)
    }

    #[test]
    fn registration_is_lifo_and_filter_zero_drains_all_newest_first() {
        let mut list = AtexitList::new();
        list.push_registration(0x1000, 0, 0); // plain atexit
        list.push_registration(0x2000, 0xAA, 0xD50);
        list.push_registration(0x3000, 0, 0xD50);
        assert_eq!(list.len(), 3);

        let mut calls = Vec::new();
        let drained = list.drain_filtered(0, |f, a| calls.push((f, a)));
        assert_eq!(drained, 3);
        // Newest first, regardless of DSO — including dso==0 nodes.
        assert_eq!(calls, vec![(0x3000, 0), (0x2000, 0xAA), (0x1000, 0)]);
        assert!(list.is_empty());
        assert_eq!(list.drain_filtered(0, |_, _| {}), 0);
    }

    #[test]
    fn filtered_drain_skips_nonmatching_and_preserves_their_order() {
        let mut list = AtexitList::new();
        list.push(node(1, 10, 0xA0));
        list.push(node(2, 20, 0xB0));
        list.push(node(3, 30, 0xA0));
        list.push(node(4, 40, 0)); // plain atexit: dso == 0

        let mut calls = Vec::new();
        let drained = list.drain_filtered(0xA0, |f, a| calls.push((f, a)));
        assert_eq!(drained, 2);
        // Matching nodes newest-first; the rest untouched, in order.
        assert_eq!(calls, vec![(3, 30), (1, 10)]);
        assert_eq!(list.nodes(), &[node(2, 20, 0xB0), node(4, 40, 0)]);

        // A non-zero filter never matches dso==0 nodes, only 0 does.
        assert_eq!(list.pop_next_matching(0xB0), Some(node(2, 20, 0xB0)));
        assert_eq!(list.pop_next_matching(0xB0), None);
        assert_eq!(list.pop_next_matching(0), Some(node(4, 40, 0)));
        assert!(list.is_empty());
    }

    #[test]
    fn pop_next_matching_scans_from_the_head_each_time() {
        let mut list = AtexitList::new();
        list.push(node(1, 0, 7));
        list.push(node(2, 0, 8));
        list.push(node(3, 0, 7));
        // Head-most match first, then continue scanning from head.
        assert_eq!(list.pop_next_matching(7), Some(node(3, 0, 7)));
        assert_eq!(list.pop_next_matching(7), Some(node(1, 0, 7)));
        assert_eq!(list.pop_next_matching(7), None);
        assert_eq!(list.nodes(), &[node(2, 0, 8)]);
    }

    #[test]
    fn intercept_decision_matches_c_register_mapping() {
        let mut cpu = Cpu::new();
        cpu.x[0] = 0xF000;
        cpu.x[1] = 0xA160;
        cpu.x[2] = 0xD500;
        assert_eq!(
            atexit_action_for("atexit", &cpu),
            AtexitAction::Register { func: 0xF000, arg: 0, dso: 0 }
        );
        assert_eq!(
            atexit_action_for("__cxa_atexit", &cpu),
            AtexitAction::Register { func: 0xF000, arg: 0xA160, dso: 0xD500 }
        );
        assert_eq!(
            atexit_action_for("__cxa_finalize", &cpu),
            AtexitAction::Finalize { dso: 0xF000 }
        );
        assert_eq!(atexit_action_for("printf", &cpu), AtexitAction::NotIntercepted);
        // Near-misses are not intercepted (exact strcmp in C).
        assert_eq!(atexit_action_for("atexit_handler", &cpu), AtexitAction::NotIntercepted);
        assert_eq!(atexit_action_for("__cxa_atexit2", &cpu), AtexitAction::NotIntercepted);
    }

    #[test]
    fn exit_codes_truncate_through_int32_first() {
        let mut cpu = Cpu::new();
        cpu.x[0] = 0x1_0000_0005;
        assert_eq!(guest_exit_code(&cpu), 5);
        cpu.x[0] = 0xFFFF_FFFF;
        assert_eq!(guest_exit_code(&cpu), -1);
        cpu.x[0] = 0xDEAD_BEEF_0000_002A;
        assert_eq!(guest_exit_code(&cpu), 42);

        assert_eq!(
            atexit_action_for("exit", &cpu),
            AtexitAction::Exit { code: 42 }
        );
        assert_eq!(
            atexit_action_for("_exit", &cpu),
            AtexitAction::ImmediateExit { code: 42 }
        );
        assert_eq!(
            atexit_action_for("_Exit", &cpu),
            AtexitAction::ImmediateExit { code: 42 }
        );
    }

    #[test]
    fn handler_stack_top_is_aligned_8mib_top_with_wrapping() {
        let base = 0x1000_0000usize as *mut u8;
        assert_eq!(handler_stack_top(base), 0x1000_0000 + 8 * 1024 * 1024);
        // Unaligned base rounds the top down to 16 bytes (C `& ~15`).
        let odd = 0x1000_0003usize as *mut u8;
        assert_eq!(handler_stack_top(odd), 0x1000_0000 + 8 * 1024 * 1024);
        // Wrapping uintptr arithmetic, as in C.
        let top = handler_stack_top(u64::MAX as *mut u8);
        assert_eq!(top, 0x7F_FFF0);
    }

    #[test]
    fn guest_call_zeroes_saves_and_restores_cpu() {
        let mut cpu = Cpu::new();
        cpu.x[0] = 0x0100;
        cpu.x[5] = 0x0505;
        cpu.x[30] = 0x1A30;
        cpu.sp = 0x5900;
        cpu.pc = 0x9C00;
        cpu.n = true;
        let saved = cpu;

        let base = 0x2000_0000usize as *mut u8;
        let r = run_guest_fn2_with(&mut cpu, 0xF00D, 0xA0, 0xA1, Some(base), |guest| {
            // Prepared state: zeroed except sp/pc/args, exactly as C.
            assert_eq!(guest.pc, 0xF00D);
            assert_eq!(guest.x[0], 0xA0);
            assert_eq!(guest.x[1], 0xA1);
            assert_eq!(guest.x[30], 0);
            assert_eq!(guest.x[5], 0);
            assert_eq!(guest.sp, handler_stack_top(base));
            assert!(!guest.n);
            guest.x[0] = 0xFFFF_FFFF_FFFF_FFFF;
            guest.x[5] = 0xD117;
            guest.sp = 0;
        });
        assert_eq!(r, -1); // (int64_t)0xFFFF...F
        assert_eq!(cpu, saved); // whole Cpu restored, as in C
    }

    #[test]
    fn guest_call_without_stack_returns_zero_and_runs_nothing() {
        let mut cpu = Cpu::new();
        cpu.x[0] = 0x1234;
        let before = cpu;
        let ran = StdCell::new(false);
        let r = run_guest_fn2_with(&mut cpu, 0xF00D, 1, 2, None, |_| ran.set(true));
        assert_eq!(r, 0);
        assert!(!ran.get());
        assert_eq!(cpu, before);
    }

    #[test]
    fn global_drain_releases_lock_and_picks_up_reregistration() {
        static TEST_LOCK: Mutex<()> = Mutex::new(());
        let _serial = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        atexit_push(1, 10, 7);
        atexit_push(2, 20, 7);
        assert_eq!(atexit_len(), 2);

        let mut calls: Vec<(u64, u64)> = Vec::new();
        let drained = drain_atexit_filtered_with(7, |f, a| {
            calls.push((f, a));
            if f == 2 {
                // Registering from inside a handler: the lock must
                // not be held across the run (deadlock otherwise),
                // and the new node becomes the head of this drain.
                atexit_push(3, 30, 7);
            }
        });
        assert_eq!(drained, 3);
        assert_eq!(calls, vec![(2, 20), (3, 30), (1, 10)]);
        assert_eq!(atexit_len(), 0);

        // Non-matching DSOs survive a filtered global drain.
        atexit_push(9, 90, 8);
        assert_eq!(drain_atexit_filtered_with(7, |_, _| {}), 0);
        assert_eq!(atexit_len(), 1);
        assert_eq!(drain_atexit_filtered_with(0, |_, _| {}), 1);
        assert_eq!(atexit_len(), 0);
    }
}
