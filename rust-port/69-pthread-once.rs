//! Slice 69 — `pthread_once` shadow state and libc++ `__call_once`
//! intercepts: per-control shadow tables under one global lock, guest
//! control-word handling, and guest init invocation via
//! `run_guest_fn2`.
//!
//! C sources ported:
//! - `src/hostcall.c:1740-1755` — the `if (!strcmp(name, "__call_once"))`
//!   block inside `host_call_dispatch` (which starts at
//!   `hostcall.c:1635`): the `once2_shadow[1024]` table, the libc++
//!   control word check, and the `run_guest_fn2(cpu.x[1], cpu.x[2], 0)`
//!   invocation.
//! - `src/hostcall.c:1756-1775` — the `if (!strcmp(name, "pthread_once"))`
//!   block: the separate `once_shadow[1024]` table, the
//!   `run_guest_handler(cpu.x[1], 0)` invocation, and the extra
//!   shadow insertion on the guest-word-done path.
//! - `src/hostcall.c:1437-1438` — the shared lock storage both blocks
//!   use, `static pthread_mutex_t g_pthread_once_lock`, and the
//!   `_Thread_local int tl_once_depth` reentrancy counter.
//! - `src/hostcall.c:1406-1417` — `run_guest_fn2` (referenced only: it
//!   saves/restores `cpu`, runs the guest function on the handler
//!   stack) and `run_guest_handler`, its one-argument wrapper.
//! - `src/tl.h:54` — `rd_mem` (the guest control word is read through
//!   it, size 8, never by direct dereference); `src/tl.h:56-58` —
//!   `strip_pac` forwarding to `strip_pac_impl` (`memory.c`, still
//!   C-owned); `src/tl.h:61-62,88-89` — `Cpu` layout, the TLS `cpu`,
//!   and the `host_call_dispatch` / `run_guest_fn2` declarations.
//!
//! Semantics preserved from the C (do not "fix" these while
//! integrating):
//! - Two *separate* shadow tables, one per intercept, each capped at
//!   1024 `{ctrl, done}` entries in insertion order:
//!   `once_shadow` for `pthread_once`, `once2_shadow` for
//!   `__call_once`. A control completed through one mechanism does
//!   not mark the other table. Lookup is first-match (`break` on the
//!   first `ctrl` hit). Entries are only ever appended with
//!   `done = 1`; there is no eviction, and at capacity a pending
//!   control simply re-runs its init on every call.
//! - Guest control memory is never written. The only guest access is
//!   `rd_mem(ctrl, 8)` — and only when the shadow lookup missed or
//!   stored `done == 0` (the C `if (!done && rd_mem(...) == 2)`
//!   short-circuit): a shadow hit never consults the guest word.
//!   Guest word `2` is the sole "already done" sentinel (the C
//!   comment at `hostcall.c:1747`: "libc++ __call_once control:
//!   0=uninit (also treat guest word 2 as done)"). Every other value
//!   — including `1`, libc++'s in-progress state — is treated as
//!   pending and runs the init. No null/invalid `ctrl` check is
//!   added; as in C, `rd_mem` on a bad `ctrl` faults the process.
//! - The two intercepts differ on the guest-word path, and the
//!   difference is preserved: `__call_once` records nothing when the
//!   guest word is `2`, while `pthread_once` appends
//!   `{ctrl, done = 1}` in that case provided no entry for `ctrl`
//!   exists yet (its `found` rescan) and the table has room.
//! - Init invocation, while the lock is held: `__call_once` runs
//!   `run_guest_fn2(x1 /* init fn */, x2 /* arg */, 0)`, discarding
//!   the result; `pthread_once` runs `run_guest_handler(x1, 0)`,
//!   i.e. `run_guest_fn2(x1, 0, 0)`, also discarding it. Then the
//!   caller appends the shadow entry (capacity permitting) — the
//!   append is unconditional in the pending branch, so an init that
//!   re-enters `pthread_once` for the same control on the same
//!   thread (see below) and records it first produces a duplicate
//!   entry in C, and here too.
//! - Both blocks return `x0 = 0` and `pc = strip_pac(x30)` on every
//!   path, whatever the init returned or whether it ran at all.
//! - Locking: one global, non-recursive lock for *both* tables, held
//!   across the guest init run — an init for any control blocks all
//!   other threads' once calls (done or not) until it finishes, and
//!   they then see the shadow entry. `__call_once` locks
//!   unconditionally (no depth check), so a nested `__call_once` —
//!   or a `__call_once` inside a `pthread_once` init, or a
//!   `pthread_once` inside a `__call_once` init (depth still 0) —
//!   deadlocks exactly as in C. `pthread_once` alone is reentrant
//!   on the same thread via `tl_once_depth`: it locks only when
//!   the thread-local depth is 0, increments before the lookup,
//!   and unlocks only when the decrement back to 0 happens in the
//!   outermost frame. A nested same-thread `pthread_once` therefore
//!   reads/writes the table without relocking.
//! - Depth/lock are released *after* the guest run but the register
//!   writes (`x0`, `pc`) happen last, as in C. (In the Rust glue the
//!   mutex guard drops at scope end, a few instructions after the
//!   register writes; no guest code runs in between and `cpu` is
//!   thread-local, so the ordering difference is unobservable. The
//!   depth decrement itself is still before the register writes.)
//!
//! Integration TODOs:
//! - Merge the locally defined `Cpu` and the `extern "C"` block with
//!   the shared definitions of slices 01/54/63/67 (`rd_mem`,
//!   `strip_pac_impl` stay C-owned in `memory.c` for now); this file
//!   is intentionally self-contained until then. `strip_pac` here is
//!   the same `tl.h:58` forwarder slice 54 ports.
//! - Run-guest storage: `run_guest_fn2` / `run_guest_handler`
//!   (`hostcall.c:1406-1417`) stay C-owned and are called as externs.
//!   The handlers snapshot `x0..x2` before the run, mirroring C
//!   reading them at the call sites; C's runner saves/restores the
//!   TLS `cpu`, and the return writes above rely on that. If the
//!   runner is ever ported to a Rust function that can unwind,
//!   convert the depth increment/decrement to an RAII guard first:
//!   a panic across the explicit decrement would strand
//!   `TL_ONCE_DEPTH > 0` and later calls would access the tables
//!   unlocked. (Today `run_guest_fn2` is `extern "C"`, so unwinding
//!   into the handlers aborts instead.) The std-mutex poison
//!   recovery in `lock_pthread_once_lock` is the same class of
//!   divergence: C's mutex has no poison concept.
//! - Lock and table storage are Rust-owned here, replacing the C
//!   `static` definitions (`hostcall.c:1437`, the function-static
//!   tables at `:1741-1742` and `:1758-1759`, and
//!   `_Thread_local int tl_once_depth` at `:1438`): one
//!   `std::sync::Mutex<()>` (`G_PTHREAD_ONCE_LOCK`, the direct
//!   stand-in for `g_pthread_once_lock`) guards both tables in
//!   `G_ONCE_TABLES`, and `TL_ONCE_DEPTH` mirrors the TLS counter.
//!   Cut both C blocks over in the same change and delete the C
//!   definitions then — do not run one C block (C lock, C table)
//!   against one Rust block (Rust lock, Rust table) in between, or
//!   the two mechanisms would silently use different locks/tables.
//!   If some future C code needs the same lock, replace the std
//!   mutex with a shared extern `pthread_mutex_t` instead.
//! - CPU threading: C operates on the `_Thread_local Cpu cpu`
//!   global; like slices 01/54/67 this port takes `&mut Cpu` in the
//!   `_with` handlers. Integration must thread it through
//!   `host_call_dispatch` or sync it with the C TLS `cpu` around
//!   the dispatch call. `true` from `try_handle_once_intercept`
//!   maps to C's `return` after setting `x0`/`pc`.
//! - Call site: at the C position in `host_call_dispatch` —
//!   `__call_once` (`hostcall.c:1740`) then `pthread_once`
//!   (`:1756`), after the `__cxa_thread_atexit` block (`:1733`) and
//!   before `qsort` (`:1776`). Name matching is the exact C
//!   `strcmp` on the bare import name (`"__call_once"` keeps both
//!   underscores; names reaching dispatch have already lost one
//!   leading `_` in `resolve_symbol`, `hostcall.c:73` — no
//!   `_pthread_once` variant is accepted, as in C).
//! - Not ported (absent in C, deliberately not added): per-control
//!   locks (the single global lock serialises every control),
//!   writing the guest control word on completion (shadow state
//!   only), honouring libc++'s `1` (in-progress) state, eviction or
//!   growth past 1024 entries, a shared table between the two
//!   mechanisms, and any non-zero return (both C blocks return 0
//!   in `x0` unconditionally, discarding the init result and — for
//!   `__call_once` — libc++'s status value).

use std::cell::Cell;
use std::ffi::{c_int, CStr};
use std::sync::{Mutex, MutexGuard};

// ---------------------------------------------------------------------------
// Constants (values preserved from the C blocks)
// ---------------------------------------------------------------------------

/// Capacity of each C shadow table: `once2_shadow[1024]`
/// (`hostcall.c:1741`) and `once_shadow[1024]` (`hostcall.c:1758`).
pub const ONCE_SHADOW_CAPACITY: usize = 1024;

/// Guest control word read size: `rd_mem(ctrl, 8)` in C.
pub const CONTROL_WORD_READ_SIZE: c_int = 8;

/// The one guest word treated as done: `rd_mem(ctrl, 8) == 2`.
pub const GUEST_CONTROL_DONE_WORD: u64 = 2;

/// `done` value stored by `record_done` (C writes `done = 1`).
pub const SHADOW_DONE_VALUE: c_int = 1;

/// The `done` local's guest-word sentinel (C assigns `done = 2`).
/// This lives in the same int domain as the shadow `done` field,
/// exactly as in C, where the two are indistinguishable after the
/// assignment except for the `pthread_once` `found` rescan.
pub const DONE_GUEST_WORD: c_int = 2;

/// Guest link-register index read for the return `pc`.
pub const LR_INDEX: usize = 30;

/// Import name matched by the first intercept, exactly as written
/// in the C `strcmp` (`hostcall.c:1740`).
pub const CALL_ONCE_NAME: &[u8] = b"__call_once";
/// Import name matched by the second intercept (`hostcall.c:1756`).
pub const PTHREAD_ONCE_NAME: &[u8] = b"pthread_once";

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]` (x30 is the last slot), `sp`,
/// `pc`, flags `N,Z,C,V` (`v_flag` is C's `V`; `v` is `v[32][2]`).
/// Only `x` and `pc` are touched here. A fresh value is all-zero,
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

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Cpu>() == 784);

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// `memory.c` — `uint64_t rd_mem(uint64_t addr, int size)`
    /// (`tl.h:54`): guarded guest-memory read (size 1, 2, 4 or 8).
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `hostcall.c:1406` — runs a guest function with two arguments
    /// on the handler stack, saving/restoring `cpu`; the guest
    /// return value is `x0` afterwards (discarded by both blocks
    /// here, as in C).
    fn run_guest_fn2(func: u64, a0: u64, a1: u64) -> i64;
    /// `memory.c:181` — conditional PAC strip (slice 54); the C call
    /// sites use the `tl.h:58` inline, which forwards here.
    fn strip_pac_impl(a: u64) -> u64;
}

/// Port of the `tl.h:58` inline wrapper: `strip_pac` forwards to
/// `strip_pac_impl`. Both handled exits set
/// `cpu.pc = strip_pac(cpu.x[30])` through this.
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    // SAFETY: plain integer argument, as in C.
    unsafe { strip_pac_impl(a) }
}

/// Port of `run_guest_handler` (`hostcall.c:1417`):
/// `(void)run_guest_fn2(fn, arg, 0)` — the result is discarded.
pub fn run_guest_handler(func: u64, arg: u64) {
    // SAFETY: `run_guest_fn2` is the C guest runner; recording the
    // discarded result mirrors the C `(void)` cast.
    unsafe {
        let _ = run_guest_fn2(func, arg, 0);
    }
}

// ---------------------------------------------------------------------------
// Shadow tables (hostcall.c:1741-1742 and 1758-1759)
// ---------------------------------------------------------------------------

/// One C shadow entry: `struct { uint64_t ctrl; int done; }`.
/// `#[repr(C)]` keeps the C layout (padding after `done`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OnceEntry {
    pub ctrl: u64,
    pub done: c_int,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<OnceEntry>() == 16);

/// One fixed-capacity shadow table (`once_shadow` /
/// `once2_shadow`): entries in append order, `len` live slots.
/// The C tables are zero-initialised statics; `len` here is C's
/// `nshadow` / `nshadow2`, kept as a field instead of a separate
/// static so the table logic is testable without the globals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OnceTable {
    entries: [OnceEntry; ONCE_SHADOW_CAPACITY],
    len: usize,
}

impl OnceTable {
    /// Empty table, as at C process start (`nshadow == 0`).
    pub const fn new() -> Self {
        Self {
            entries: [OnceEntry { ctrl: 0, done: 0 }; ONCE_SHADOW_CAPACITY],
            len: 0,
        }
    }

    pub const fn capacity(&self) -> usize {
        ONCE_SHADOW_CAPACITY
    }

    /// Live entries (`nshadow` / `nshadow2` in C).
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_full(&self) -> bool {
        self.len >= self.capacity()
    }

    /// The live entries, in insertion order.
    pub fn entries(&self) -> &[OnceEntry] {
        &self.entries[..self.len]
    }

    /// First-match lookup, exactly C's loop with `break`:
    /// `for (i = 0; i < n; i++) if (entry.ctrl == ctrl) { done =
    /// entry.done; break; }`. Later duplicates (reachable via the
    /// nested-`pthread_once` quirk) are invisible to it.
    pub fn lookup(&self, ctrl: u64) -> Option<OnceEntry> {
        self.entries().iter().find(|e| e.ctrl == ctrl).copied()
    }

    /// Unconditional append of `{ctrl, done = 1}` if a slot remains
    /// (C's `if (n < 1024) { shadow[n] = ...; n++; }`). Returns
    /// whether the entry was recorded; callers ignore the result
    /// exactly as C ignores the full-table case. Deliberately does
    /// *not* de-duplicate: whether to check first is the caller's
    /// business (`pthread_once`'s guest-word path does; the pending
    /// path in both blocks does not).
    pub fn record_done(&mut self, ctrl: u64) -> bool {
        if self.len >= self.capacity() {
            return false;
        }
        self.entries[self.len] = OnceEntry {
            ctrl,
            done: SHADOW_DONE_VALUE,
        };
        self.len += 1;
        true
    }
}

/// Both shadow tables side by side: the two C function-statics,
/// which share the one lock but no state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OnceTables {
    /// `once_shadow` (`hostcall.c:1758`), for `pthread_once`.
    pub pthread_once: OnceTable,
    /// `once2_shadow` (`hostcall.c:1741`), for `__call_once`.
    pub call_once: OnceTable,
}

impl OnceTables {
    pub const fn new() -> Self {
        Self {
            pthread_once: OnceTable::new(),
            call_once: OnceTable::new(),
        }
    }
}

/// What one intercept decided, mirroring the C `done` local's
/// path through the block. `GuestWordDone` is the `done == 2`
/// sentinel path (in practice reached via the guest word; a
/// hand-stored `done == 2` entry, which the drivers never write,
/// would also land here).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnceOutcome {
    /// Shadow pending and guest word not `2`: the init ran and
    /// `{ctrl, 1}` was appended if the table had room.
    RanInit,
    /// Shadow hit with non-zero `done` other than the sentinel:
    /// init not run, guest word not consulted, nothing recorded.
    ShadowDone,
    /// `done == 2`: init not run. `drive_call_once` records
    /// nothing here; `drive_pthread_once` records `{ctrl, 1}` if
    /// no entry existed and the table had room.
    GuestWordDone,
}

/// `__call_once` table logic (`hostcall.c:1744-1752`, lock handling
/// excluded — the caller holds `g_pthread_once_lock` throughout,
/// across the guest run). `read_word` is `rd_mem(addr, 8)` and is
/// consulted only on a shadow miss/`done == 0`, exactly as C's
/// short-circuit; `run_guest` is called as
/// `run_guest(init_fn, init_arg)`, standing for
/// `run_guest_fn2(cpu.x[1], cpu.x[2], 0)` with its result discarded.
pub fn drive_call_once(
    table: &mut OnceTable,
    ctrl: u64,
    init_fn: u64,
    init_arg: u64,
    read_word: impl FnOnce(u64) -> u64,
    run_guest: impl FnOnce(u64, u64),
) -> OnceOutcome {
    let mut done = table.lookup(ctrl).map_or(0, |e| e.done);
    // libc++ control: 0 = uninit; also treat guest word 2 as done.
    if done == 0 && read_word(ctrl) == GUEST_CONTROL_DONE_WORD {
        done = DONE_GUEST_WORD;
    }
    if done == 0 {
        run_guest(init_fn, init_arg);
        // C: append if nshadow2 < 1024. The lookup just above copied
        // its result out, so no table borrow spans the guest run;
        // a (here unreachable, lock-wise) same-thread reentry during
        // the run would simply shift this append, as in C.
        table.record_done(ctrl);
        OnceOutcome::RanInit
    } else if done == DONE_GUEST_WORD {
        // No shadow insertion on this path — the difference from
        // `pthread_once` below, preserved.
        OnceOutcome::GuestWordDone
    } else {
        OnceOutcome::ShadowDone
    }
}

/// `pthread_once` table logic (`hostcall.c:1763-1772`, lock and
/// depth handling excluded — the caller holds
/// `g_pthread_once_lock` throughout, freshly or inherited, and has
/// already incremented `tl_once_depth`). `run_guest` stands for
/// `run_guest_handler(init_fn, 0)` ==
/// `run_guest_fn2(init_fn, 0, 0)`.
pub fn drive_pthread_once(
    table: &mut OnceTable,
    ctrl: u64,
    init_fn: u64,
    read_word: impl FnOnce(u64) -> u64,
    run_guest: impl FnOnce(u64, u64),
) -> OnceOutcome {
    let lookup = table.lookup(ctrl);
    let mut done = lookup.map_or(0, |e| e.done);
    if done == 0 && read_word(ctrl) == GUEST_CONTROL_DONE_WORD {
        done = DONE_GUEST_WORD;
    }
    if done == 0 {
        run_guest(init_fn, 0);
        // C: append if nshadow < 1024, unconditionally — no
        // recheck. A nested same-thread `pthread_once` for this
        // `ctrl` during the run (depth > 0, lock inherited) would
        // have recorded it already, and this second append creates
        // the duplicate C creates. First-match lookup makes the
        // duplicate harmless, as in C.
        table.record_done(ctrl);
        OnceOutcome::RanInit
    } else {
        // C's `else if (nshadow < 1024)` + `found` rescan +
        // `if (!found && done == 2)`: record only for the guest-word
        // sentinel with no pre-existing entry. No guest code runs
        // between the lookup above and this branch, so reusing
        // `lookup` for `found` is the same scan with the same
        // result; `record_done` itself performs the capacity check.
        if done == DONE_GUEST_WORD && lookup.is_none() {
            table.record_done(ctrl);
        }
        if done == DONE_GUEST_WORD {
            OnceOutcome::GuestWordDone
        } else {
            OnceOutcome::ShadowDone
        }
    }
}

// ---------------------------------------------------------------------------
// Intercept blocks with dependencies injected (hostcall.c:1740-1775)
// ---------------------------------------------------------------------------

/// The `__call_once` block (`hostcall.c:1740-1754`) with its guest
/// dependencies as parameters, for testing without the C `rd_mem`
/// registry or the guest runner. Precondition, as at the C call
/// site: the caller holds `g_pthread_once_lock` (the real wrapper
/// below locks unconditionally, as C does). Sets
/// `x0 = 0`, `pc = strip_pac_fn(x30)` on every path.
pub fn handle_call_once_with(
    cpu: &mut Cpu,
    table: &mut OnceTable,
    read_word: impl FnOnce(u64) -> u64,
    run_guest: impl FnOnce(u64, u64),
    strip_pac_fn: impl FnOnce(u64) -> u64,
) -> OnceOutcome {
    let outcome = drive_call_once(table, cpu.x[0], cpu.x[1], cpu.x[2], read_word, run_guest);
    cpu.x[0] = 0;
    cpu.pc = strip_pac_fn(cpu.x[LR_INDEX]);
    outcome
}

/// The `pthread_once` block (`hostcall.c:1756-1774`, real lock
/// acquisition excluded) with its guest dependencies as parameters.
/// `depth` is this thread's `tl_once_depth` cell: incremented
/// before the lookup and decremented after, exactly as C — while
/// the init runs, a nested same-thread call observes the raised
/// depth (and, in the real wrapper, skips relocking). The caller
/// must hold `g_pthread_once_lock` (freshly taken, or inherited
/// from an outer `pthread_once` frame on this thread), and is
/// responsible for the matching unlock when the depth decrement
/// reaches 0. Sets `x0 = 0`, `pc = strip_pac_fn(x30)` last, as C.
pub fn handle_pthread_once_with(
    cpu: &mut Cpu,
    table: &mut OnceTable,
    depth: &Cell<c_int>,
    read_word: impl FnOnce(u64) -> u64,
    run_guest: impl FnOnce(u64, u64),
    strip_pac_fn: impl FnOnce(u64) -> u64,
) -> OnceOutcome {
    depth.set(depth.get() + 1);
    let outcome = drive_pthread_once(table, cpu.x[0], cpu.x[1], read_word, run_guest);
    depth.set(depth.get() - 1);
    cpu.x[0] = 0;
    cpu.pc = strip_pac_fn(cpu.x[LR_INDEX]);
    outcome
}

// ---------------------------------------------------------------------------
// Global binding: the one lock, both tables, the TLS depth counter
// (hostcall.c:1437-1438 plus the two function-statics; see TODOs)
// ---------------------------------------------------------------------------

/// Stand-in for C's `static pthread_mutex_t g_pthread_once_lock`
/// (`hostcall.c:1437`): one non-reentrant lock for both tables.
static G_PTHREAD_ONCE_LOCK: Mutex<()> = Mutex::new(());

/// `UnsafeCell` wrapper so the tables can live in a static and be
/// reached under the lock (or, for nested `pthread_once`, under a
/// lock this thread already holds — the `tl_once_depth > 0`
/// invariant). `Sync` is asserted on that invariant; see
/// `once_tables_mut`.
struct OnceTablesCell(std::cell::UnsafeCell<OnceTables>);

// SAFETY: every access goes through `once_tables_mut`, whose caller
// must hold `G_PTHREAD_ONCE_LOCK` (freshly, or inherited via
// `TL_ONCE_DEPTH > 0` on the same thread), so no two threads can
// reach the tables concurrently.
unsafe impl Sync for OnceTablesCell {}

/// The two C function-static shadow tables (`hostcall.c:1741`,
/// `:1758`), Rust-owned (see TODOs).
static G_ONCE_TABLES: OnceTablesCell = OnceTablesCell(std::cell::UnsafeCell::new(OnceTables::new()));

thread_local! {
    /// Mirrors `_Thread_local int tl_once_depth = 0`
    /// (`hostcall.c:1438`).
    static TL_ONCE_DEPTH: Cell<c_int> = Cell::new(0);
}

/// Take `G_PTHREAD_ONCE_LOCK`, recovering from poison instead of
/// panicking. Deviation (see TODOs): C's mutex has no poison; the
/// recovery only matters if a Rust frame panics while holding the
/// lock, which cannot happen through the `extern "C"` runner.
// Only called while no guard for this mutex is already held by
// this thread — std mutexes are non-reentrant, matching C here.
fn lock_pthread_once_lock() -> MutexGuard<'static, ()> {
    G_PTHREAD_ONCE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Reach the global tables.
///
/// # Safety
/// The caller must hold `G_PTHREAD_ONCE_LOCK` — freshly (a live
/// guard in its frame) or inherited (`TL_ONCE_DEPTH > 0` on this
/// thread, meaning an outer `pthread_once` frame holds it). The
/// returned reference must not be dereferenced across a guest init
/// run: both drivers copy the lookup result out before running and
/// only record afterwards, so a nested same-thread `pthread_once`
/// mutating the tables during the run — the C static-array
/// behaviour — never overlaps a live dereference.
unsafe fn once_tables_mut() -> &'static mut OnceTables {
    // SAFETY: per the caller contract above; `G_ONCE_TABLES` is a
    // valid, properly aligned `UnsafeCell<OnceTables>` static.
    unsafe { &mut *G_ONCE_TABLES.0.get() }
}

/// The `__call_once` intercept (`hostcall.c:1740-1755`) against the
/// real globals: unconditional lock, `once2_shadow` table,
/// `rd_mem(ctrl, 8)`, `run_guest_fn2(x1, x2, 0)`, then
/// `x0 = 0`, `pc = strip_pac(x30)`.
pub fn handle_call_once(cpu: &mut Cpu) {
    // C: pthread_mutex_lock(&g_pthread_once_lock) — unconditional,
    // no depth check (see the header deadlock notes).
    let _guard = lock_pthread_once_lock();
    // SAFETY: the guard above holds the lock for this whole call.
    let tables = unsafe { once_tables_mut() };
    let _ = handle_call_once_with(
        cpu,
        &mut tables.call_once,
        |addr| {
            // SAFETY: `rd_mem` is the C guarded guest-memory read.
            unsafe { rd_mem(addr, CONTROL_WORD_READ_SIZE) }
        },
        |func, arg| {
            // SAFETY: C `run_guest_fn2(cpu.x[1], cpu.x[2], 0)`; the
            // result is discarded, as in C.
            unsafe {
                let _ = run_guest_fn2(func, arg, 0);
            }
        },
        strip_pac,
    );
    // Guard drops here (unlock), after the register writes; see the
    // header note on why that ordering is unobservable.
}

/// The `pthread_once` intercept (`hostcall.c:1756-1774`) against
/// the real globals: lock only at depth 0, `once_shadow` table,
/// `rd_mem(ctrl, 8)`, `run_guest_handler(x1, 0)`, then `x0 = 0`,
/// `pc = strip_pac(x30)`.
pub fn handle_pthread_once(cpu: &mut Cpu) {
    // C: `if (tl_once_depth == 0) pthread_mutex_lock(...)`, then
    // `tl_once_depth++` inside `handle_pthread_once_with`; at the
    // end `if (--tl_once_depth == 0) pthread_mutex_unlock(...)` —
    // the decrement happens in `_with`, the unlock is this guard's
    // drop, which fires exactly when this frame was the outermost
    // locker (a nested frame holds no guard to drop).
    let inherited = TL_ONCE_DEPTH.with(|d| d.get() != 0);
    let _guard = if inherited {
        None
    } else {
        Some(lock_pthread_once_lock())
    };
    // SAFETY: freshly locked above, or inherited from an outer
    // `pthread_once` frame on this thread (`TL_ONCE_DEPTH > 0`).
    let tables = unsafe { once_tables_mut() };
    let _ = TL_ONCE_DEPTH.with(|depth| {
        handle_pthread_once_with(
            cpu,
            &mut tables.pthread_once,
            depth,
            |addr| {
                // SAFETY: `rd_mem` is the C guarded guest-memory read.
                unsafe { rd_mem(addr, CONTROL_WORD_READ_SIZE) }
            },
            run_guest_handler,
            strip_pac,
        )
    });
}

/// Dispatch form for `host_call_dispatch`: the two C blocks in
/// their C order (disjoint exact names, so the order is
/// unobservable). `true` means handled (C's `return` after setting
/// `x0`/`pc`); `false` leaves the CPU untouched for the next
/// dispatch case, as C falls through. Matching is exact `strcmp`
/// on the bare import name — see the call-site TODO.
pub fn try_handle_once_intercept(cpu: &mut Cpu, name: &CStr) -> bool {
    let name = name.to_bytes();
    if name == CALL_ONCE_NAME {
        handle_call_once(cpu);
        true
    } else if name == PTHREAD_ONCE_NAME {
        handle_pthread_once(cpu);
        true
    } else {
        false
    }
}

// ---------------------------------------------------------------------------
// Tests: drivers and `_with` blocks over local tables. The real
// wrappers (`handle_call_once` / `handle_pthread_once` /
// `try_handle_once_intercept` on a match) call the C `rd_mem` /
// `run_guest_fn2` externs and are exercised at integration only.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::ffi::CString;

    const CTRL: u64 = 0x1000_2000;
    const INIT: u64 = 0x1000_3000;
    const ARG: u64 = 0x1000_4000;

    /// Strip stand-in for tests: bare 48-bit mask.
    fn fake_strip(a: u64) -> u64 {
        a & 0x0000_FFFF_FFFF_FFFF
    }

    fn cpu_for(x0: u64, x1: u64, x2: u64) -> Cpu {
        let mut cpu = Cpu::new();
        cpu.x[0] = x0;
        cpu.x[1] = x1;
        cpu.x[2] = x2;
        cpu.x[30] = 0xABCD_0000_0000_5000;
        cpu.pc = 0x7777;
        cpu
    }

    #[test]
    fn call_once_pending_runs_init_with_arg_and_records() {
        let mut table = OnceTable::new();
        let reads = Cell::new(0u64);
        let runs = RefCell::new(Vec::new());
        let outcome = drive_call_once(
            &mut table,
            CTRL,
            INIT,
            ARG,
            |addr| {
                reads.set(reads.get() + 1);
                assert_eq!(addr, CTRL);
                0 // guest word 0 = uninit
            },
            |f, a| runs.borrow_mut().push((f, a)),
        );
        assert_eq!(outcome, OnceOutcome::RanInit);
        assert_eq!(reads.get(), 1);
        assert_eq(*runs.borrow(), vec![(INIT, ARG)]);
        assert_eq!(
            table.entries(),
            &[OnceEntry { ctrl: CTRL, done: 1 }]
        );

        // Second call: shadow hit — no run, and the C short-circuit
        // means the guest word is not even read.
        let outcome = drive_call_once(
            &mut table,
            CTRL,
            INIT,
            ARG,
            |_| panic!("rd_mem must be short-circuited on a shadow hit"),
            |_, _| panic!("init must not re-run"),
        );
        assert_eq!(outcome, OnceOutcome::ShadowDone);
        assert_eq!(table.len(), 1, "no duplicate record");
    }

    #[test]
    fn call_once_guest_word_two_skips_run_and_records_nothing() {
        // The __call_once side of the asymmetry: guest word 2 is
        // done, but no shadow entry is inserted (unlike
        // pthread_once below).
        let mut table = OnceTable::new();
        for _ in 0..2 {
            let outcome = drive_call_once(
                &mut table,
                CTRL,
                INIT,
                ARG,
                |_| GUEST_CONTROL_DONE_WORD,
                |_, _| panic!("init must not run"),
            );
            assert_eq!(outcome, OnceOutcome::GuestWordDone);
            assert!(table.is_empty(), "call_once inserts nothing here");
        }
    }

    #[test]
    fn only_guest_word_two_is_done_everything_else_runs() {
        // libc++ 1 (in-progress) and any other value: pending in C.
        for word in [0u64, 1, 3, u64::MAX] {
            let mut table = OnceTable::new();
            let runs = Cell::new(0);
            let outcome = drive_call_once(
                &mut table,
                CTRL,
                INIT,
                ARG,
                |_| word,
                |_, _| runs.set(runs.get() + 1),
            );
            assert_eq!(outcome, OnceOutcome::RanInit, "word {word:#x}");
            assert_eq!(runs.get(), 1);
            assert_eq!(table.len(), 1);
        }
    }

    #[test]
    fn pthread_once_pending_runs_with_zero_arg_and_records() {
        let mut table = OnceTable::new();
        let runs = RefCell::new(Vec::new());
        let outcome = drive_pthread_once(
            &mut table,
            CTRL,
            INIT,
            |_| 0,
            |f, a| runs.borrow_mut().push((f, a)),
        );
        assert_eq!(outcome, OnceOutcome::RanInit);
        // run_guest_handler(cpu.x[1], 0) == run_guest_fn2(x1, 0, 0).
        assert_eq!(*runs.borrow(), vec![(INIT, 0)]);
        assert_eq!(table.entries(), &[OnceEntry { ctrl: CTRL, done: 1 }]);

        let outcome = drive_pthread_once(
            &mut table,
            CTRL,
            INIT,
            |_| panic!("rd_mem must be short-circuited on a shadow hit"),
            |_, _| panic!("init must not re-run"),
        );
        assert_eq!(outcome, OnceOutcome::ShadowDone);
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn pthread_once_guest_word_two_records_shadow_without_running() {
        // The pthread_once side of the asymmetry: guest word 2
        // inserts {ctrl, 1} so later calls are pure shadow hits.
        let mut table = OnceTable::new();
        let outcome = drive_pthread_once(
            &mut table,
            CTRL,
            INIT,
            |_| GUEST_CONTROL_DONE_WORD,
            |_, _| panic!("init must not run"),
        );
        assert_eq!(outcome, OnceOutcome::GuestWordDone);
        assert_eq!(table.entries(), &[OnceEntry { ctrl: CTRL, done: 1 }]);

        // Now a shadow hit: the guest word (still 2) is not read.
        let outcome = drive_pthread_once(
            &mut table,
            CTRL,
            INIT,
            |_| panic!("rd_mem must be short-circuited on a shadow hit"),
            |_, _| panic!("init must not run"),
        );
        assert_eq!(outcome, OnceOutcome::ShadowDone);
    }

    #[test]
    fn pthread_once_guest_word_two_with_zero_done_entry_records_nothing() {
        // C's `found` rescan quirk: an existing entry with
        // done == 0 (unreachable through record_done, planted here
        // directly) makes the first-match lookup report pending,
        // the guest word then yields done == 2, but `found` scans
        // *all* entries and finds the zero entry — so nothing is
        // appended.
        let mut table = OnceTable::new();
        table.entries[0] = OnceEntry { ctrl: CTRL, done: 0 };
        table.len = 1;
        let outcome = drive_pthread_once(
            &mut table,
            CTRL,
            INIT,
            |_| GUEST_CONTROL_DONE_WORD,
            |_, _| panic!("init must not run"),
        );
        assert_eq!(outcome, OnceOutcome::GuestWordDone);
        assert_eq!(table.len(), 1, "found == 1 suppresses the insert");
    }

    #[test]
    fn lookup_is_first_match_even_over_a_later_done_duplicate() {
        // C breaks at the first hit: a planted done==0 entry in
        // front of a done==1 duplicate makes the control pending.
        let mut table = OnceTable::new();
        table.entries[0] = OnceEntry { ctrl: CTRL, done: 0 };
        table.entries[1] = OnceEntry { ctrl: CTRL, done: 1 };
        table.len = 2;
        assert_eq!(table.lookup(CTRL).map(|e| e.done), Some(0));

        let outcome = drive_call_once(
            &mut table,
            CTRL,
            INIT,
            ARG,
            |_| 0,
            |_, _| {},
        );
        assert_eq!(outcome, OnceOutcome::RanInit);
        // The pending branch appends unconditionally: a third
        // duplicate appears, exactly as in C.
        assert_eq!(table.len(), 3);
        assert_eq!(table.entries()[2], OnceEntry { ctrl: CTRL, done: 1 });
    }

    #[test]
    fn nested_record_during_init_produces_duplicate_like_c() {
        // Simulates a nested same-thread pthread_once for the same
        // control recording done during the outer init run (via the
        // global table in the real glue): the outer pending branch
        // then appends its own entry regardless.
        let mut table = OnceTable::new();
        let raw: *mut OnceTable = &mut table;
        let outcome = drive_pthread_once(
            &mut table,
            CTRL,
            INIT,
            |_| 0,
            |_, _| {
                // SAFETY: test-only stand-in for the nested call's
                // record into the same (here raw-reached) table.
                unsafe {
                    (*raw).record_done(CTRL);
                }
            },
        );
        assert_eq!(outcome, OnceOutcome::RanInit);
        assert_eq!(
            table.entries(),
            &[
                OnceEntry { ctrl: CTRL, done: 1 },
                OnceEntry { ctrl: CTRL, done: 1 },
            ]
        );
    }

    #[test]
    fn tables_are_independent_between_mechanisms() {
        let mut tables = OnceTables::new();
        // Complete CTRL through __call_once only...
        assert_eq!(
            drive_call_once(&mut tables.call_once, CTRL, INIT, ARG, |_| 0, |_, _| {}),
            OnceOutcome::RanInit
        );
        assert!(tables.pthread_once.is_empty());
        // ...pthread_once still considers it pending and runs.
        let runs = Cell::new(0);
        assert_eq!(
            drive_pthread_once(&mut tables.pthread_once, CTRL, INIT, |_| 0, |_, _| {
                runs.set(runs.get() + 1);
            }),
            OnceOutcome::RanInit
        );
        assert_eq!(runs.get(), 1);
        assert_eq!(tables.call_once.len(), 1);
        assert_eq!(tables.pthread_once.len(), 1);
    }

    #[test]
    fn full_table_reruns_pending_init_and_never_records() {
        let mut table = OnceTable::new();
        for i in 0..ONCE_SHADOW_CAPACITY {
            assert!(table.record_done(0x2000 + i as u64));
        }
        assert!(table.is_full());
        assert!(!table.record_done(CTRL));

        // Pending + full: C still runs the init every call.
        for _ in 0..2 {
            let runs = Cell::new(0);
            let outcome = drive_call_once(
                &mut table,
                CTRL,
                INIT,
                ARG,
                |_| 0,
                |_, _| runs.set(runs.get() + 1),
            );
            assert_eq!(outcome, OnceOutcome::RanInit);
            assert_eq!(runs.get(), 1);
            assert_eq!(table.len(), ONCE_SHADOW_CAPACITY);
        }
        // Guest-word-done + full (pthread_once): no run, and the
        // insert is suppressed by capacity.
        let outcome = drive_pthread_once(
            &mut table,
            CTRL,
            INIT,
            |_| GUEST_CONTROL_DONE_WORD,
            |_, _| panic!("init must not run"),
        );
        assert_eq!(outcome, OnceOutcome::GuestWordDone);
        assert_eq!(table.len(), ONCE_SHADOW_CAPACITY);
        assert_eq!(table.lookup(CTRL), None);
        // A resident entry at capacity is still a clean shadow hit.
        assert_eq!(table.lookup(0x2000).map(|e| e.done), Some(1));
    }

    #[test]
    fn call_once_with_block_extracts_args_and_sets_return_regs() {
        let mut cpu = cpu_for(CTRL, INIT, ARG);
        let mut table = OnceTable::new();
        let runs = RefCell::new(Vec::new());
        let outcome = handle_call_once_with(
            &mut cpu,
            &mut table,
            |addr| {
                assert_eq!(addr, CTRL);
                0
            },
            |f, a| runs.borrow_mut().push((f, a)),
            fake_strip,
        );
        assert_eq!(outcome, OnceOutcome::RanInit);
        assert_eq!(*runs.borrow(), vec![(INIT, ARG)]);
        assert_eq!(cpu.x[0], 0, "x0 = 0 on every path");
        assert_eq!(cpu.pc, 0x5000, "pc = strip_pac(x30)");
        assert_eq!(cpu.x[1], INIT, "other registers untouched");
        assert_eq!(cpu.x[2], ARG);
    }

    #[test]
    fn pthread_once_with_block_raises_depth_during_run_only() {
        let mut cpu = cpu_for(CTRL, INIT, 0xDEAD);
        let mut table = OnceTable::new();
        let depth = Cell::new(0);
        let depth_during_run = Cell::new(-1);
        let outcome = handle_pthread_once_with(
            &mut cpu,
            &mut table,
            &depth,
            |_| 0,
            |f, a| {
                assert_eq!((f, a), (INIT, 0));
                depth_during_run.set(depth.get());
            },
            fake_strip,
        );
        assert_eq!(outcome, OnceOutcome::RanInit);
        assert_eq!(depth_during_run.get(), 1, "depth raised across the run");
        assert_eq!(depth.get(), 0, "depth restored afterwards");
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, 0x5000);
        assert_eq!(cpu.x[2], 0xDEAD, "x2 is not an argument here");

        // Already-done path: depth still brackets the (empty) call
        // and the return registers are set identically. (x0 must be
        // reset to CTRL: the first handled call zeroed it, and a
        // fresh guest call would arrive with its own arguments.)
        cpu.x[0] = CTRL;
        let outcome = handle_pthread_once_with(
            &mut cpu,
            &mut table,
            &depth,
            |_| panic!("shadow hit must not read the guest word"),
            |_, _| panic!("init must not re-run"),
            fake_strip,
        );
        assert_eq!(outcome, OnceOutcome::ShadowDone);
        assert_eq!(depth.get(), 0);
        assert_eq!((cpu.x[0], cpu.pc), (0, 0x5000));
    }

    #[test]
    fn dispatch_matches_only_the_two_exact_names() {
        // Non-matching names fall through with the CPU untouched;
        // matching names would call the C externs, so only the
        // false paths are exercised here (true paths are
        // integration-tested through handle_*_with above plus the
        // thin real wrappers).
        for name in ["", "qsort", "_pthread_once", "pthread_once2", "_call_once"] {
            let mut cpu = cpu_for(CTRL, INIT, ARG);
            let before = cpu;
            assert!(!try_handle_once_intercept(&mut cpu, &CString::new(name).unwrap()), "{name}");
            assert_eq!(cpu.x, before.x, "{name}");
            assert_eq!(cpu.pc, before.pc, "{name}");
        }
        // The exact constants are what the C strcmp calls use.
        assert_eq!(CALL_ONCE_NAME, &b"__call_once"[..]);
        assert_eq!(PTHREAD_ONCE_NAME, &b"pthread_once"[..]);
    }
}
