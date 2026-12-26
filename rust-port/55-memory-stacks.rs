//! Slice 55 — guest stack allocation: the main and per-thread guarded
//! 8 MiB stacks, the 8 MiB handler scratch stack, and the IMP
//! nested-call cursor stack (512-byte frame + 128 KiB reserve/level).
//!
//! C sources ported:
//! - `src/main.c:130-136` — `run_mode` main guest stack: `mmap` of
//!   `8 MiB + 0x1000` RW anonymously, guard page via unchecked
//!   `mprotect(stk, 0x1000, PROT_NONE)`, `add_region` covering the
//!   guard page too, `perror("tl-run: stack mmap")` + return 126 on
//!   `MAP_FAILED`. The initial SP (`stk + 0x1000 + stacksz`, unmasked)
//!   is [`GuestStack::top_sp`].
//! - `src/hostcall.c:2195-2218` — `guest_thread_entry`: same guarded
//!   allocation (silent `NULL` return on failure), masked initial SP,
//!   `run_interp`, `drain_tlv_dtors`, detached bookkeeping, unchecked
//!   `munmap`, conditional `free(ctx)`. `ThreadCtx` mirrors
//!   `src/hostcall.c:220-225` (host/guest_start/arg/retval/detached/next);
//!   the `pthread_create` call site at `hostcall.c:1839-1849` is context
//!   only (calloc + list insert + `pthread_create` are not stacks).
//! - `src/hostcall.c:1394,1399-1416` — `_Thread_local g_handler_stack`,
//!   `ensure_handler_stack` (8 MiB, *no* guard page, `add_region` on
//!   success only) and `run_guest_fn2`/`run_guest_handler`, which reset
//!   SP to the handler-stack top on every call.
//! - `src/hostcall.c:463-501` — `_Thread_local tl_guestcall_sp_cursor`
//!   and `g_imp_stack`, and `guest_call_imp_regs`: lazy 8 MiB mapping
//!   (no guard), `top = (base + 8 MiB) & ~15`, cursor seeded to `top`,
//!   per-call frame at `(cursor - 512) & ~15`, cursor then advanced to
//!   `newsp - 128 KiB`, reset-to-top when the frame would drop below
//!   `base + 1 MiB`, unconditional cursor restore on return. Callers
//!   (`guest_call_imp` :502-509, :875, :1084, :1623) are context only.
//! - `src/interp.c:4` + `src/tl.h:61-64` — `_Thread_local Cpu cpu`
//!   storage/layout and `run_interp`, consumed by the IMP/handler calls.
//! - `src/memory.c:31` / `src/tl.h:51` — `add_region`, referenced only
//!   (the registry itself is slice 56); declared `extern "C"` here.
//!
//! C semantics preserved verbatim (quirks included, do not "fix"):
//! - Guard page is the *low* page of the main/thread mapping and is
//!   included in the registered region, so `in_regions` answers true
//!   for it even though the host mapping is `PROT_NONE` there. The
//!   usable stack is `[base + 0x1000, base + 0x1000 + 8 MiB)`.
//! - Both guarded `mprotect`s are unchecked: a failing `mprotect`
//!   silently leaves the guard page RW. The main SP is unmasked
//!   (`main.c:136`) while the thread SP is `& ~15` (`hostcall.c:2203`);
//!   the values coincide for the page-aligned `mmap` base, and both
//!   formulas are kept separate below.
//! - Main stack is never `munmap`ped (process lifetime). Handler and
//!   IMP stacks are thread-lifetime and likewise never unmapped.
//! - Thread exit `munmap`s the stack but never calls
//!   `remove_region_range`: one live registry slot leaks per guest
//!   thread. Slice 56 TODO 3 / gate R5 flags the pairing; adopting it
//!   here is a deliberate deviation for the integrator, not done (and
//!   the `munmap` return stays ignored, as in C).
//! - Handler-stack `MAP_FAILED` *poison*: C stores the `-1` sentinel
//!   in `g_handler_stack` and only checks it on the allocating call;
//!   later calls see a non-null slot and `ensure_handler_stack`
//!   returns success with SP = `(-1 + 8 MiB) & ~15` (wrapped). The IMP
//!   stack instead resets its slot to `NULL` on failure and retries.
//!   Both behaviours are ported exactly as written; see TODO 5.
//! - IMP cursor: the reset-to-top on low water (`newsp < base + 1 MiB`,
//!   strict) recycles the same 8 MiB mapping — beyond ~55 nested
//!   levels the "new" frame at `top - 512` overwrites the outermost
//!   live frame's stack bytes. Cursor restoration is `base` (the
//!   pre-call cursor, after the 0 -> top seeding) even when a reset
//!   happened. Stack-bytes copying is clamped to 512 and otherwise
//!   leaves stale bytes; nothing is ever cleared.
//! - `run_guest_fn2` resets SP to the handler top on *every* call
//!   (nested calls reuse the same top bytes) and fully restores the
//!   saved CPU, returning only `x0` — unlike `guest_call_imp_regs`,
//!   which patches back `x0/x1/v0/v1` and sets `pc = strip_pac(x30)`
//!   from the *restored* (caller's) LR.
//!
//! Integration TODOs:
//! 1. Deduplicate the local `Cpu`/`CPU` mirror and the
//!    `g_imp_stack` / `tl_guestcall_sp_cursor` / `g_handler_stack`
//!    thread-locals with the shared definitions (slices 01/09/54) and
//!    with C's `_Thread_local` storage (`interp.c:4`, `hostcall.c:463-464,
//!    1394`). Until cutover these mirrors are slice-local; do not run
//!    C and Rust versions against the same stack slots. In
//!    particular the extern `run_interp` must operate on the *same*
//!    CPU storage these helpers snapshot (see slice 54's `CPU`).
//! 2. `add_region` is slice 56 (`memory.c:31`); wire the extern decl
//!    to it at integration. Failure text/exit codes stay as in C:
//!    main stack `perror` + 126, thread stack silent `NULL`, handler
//!    stack boolean, IMP stack `false` with no CPU/cursor side effect.
//! 3. Thread teardown pairing (slice 56 TODO 3): call
//!    `remove_region_range(base, base + map_len)` after a successful
//!    thread `munmap`, or the registry leaks one slot per thread.
//!    Deliberate deviation from the C quoted above; decide with the
//!    region-cap work, do not smuggle it in silently.
//! 4. `run_mode`'s argv/envp layout descending from the main SP
//!    (`main.c:137-164`: strings, `[argc][argv][NULL][envp][NULL]…`
//!    arrays, `x0..x3` seeding, LR = 0 sentinel) is out of this slice;
//!    [`alloc_main_guest_stack`] returns the stack and its top SP for
//!    that code. `guest_call_imp` (`hostcall.c:502-509`) likewise
//!    stays with its callers.
//! 5. Handler `MAP_FAILED` poison (above): the faithful port keeps
//!    it. Fixing it to reset-to-NULL like the IMP stack is a one-line
//!    deliberate deviation — take it only with a test that fails
//!    `mmap` once and asserts a retry, and call it out in the commit.
//! 6. `guest_thread_entry` is a plain Rust `extern "C"` fn here; export
//!    it (`#[no_mangle]`) only at cutover, when the `pthread_create`
//!    site (TODO/context above) is ported to pass it as the start
//!    routine. `ThreadCtx.host` (`pthread_t`, an opaque pointer on
//!    darwin) is mirrored as `*mut c_void`; `g_threads` bookkeeping
//!    uses a Rust `Mutex` in place of C's `g_threads_lock` (:227)
//!    until the storage unifies (TODO 1).

use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::Mutex;

// ---------------------------------------------------------------------------
// Constants (literals as in C; page size is the hard-coded 0x1000, cf. slice 37)
// ---------------------------------------------------------------------------

/// Page/guard granularity hard-coded in C (`0x1000` everywhere below).
pub const PAGE_SIZE: usize = 0x1000;
pub const PAGE_SIZE_U64: u64 = 0x1000;

/// `size_t stacksz = 8*1024*1024` at every site (`main.c:131`,
/// `hostcall.c:2197`, `ssz` at :1401, `main.c`/`hostcall.c` IMP at :468).
pub const GUEST_STACK_SIZE: usize = 8 * 1024 * 1024;
pub const GUEST_STACK_SIZE_U64: u64 = 8 * 1024 * 1024;

/// Guard page prepended at the *low* end of main/thread stacks and
/// `mprotect`ed `PROT_NONE` (first page only, unchecked).
pub const GUARD_SIZE: usize = PAGE_SIZE;

/// Total `mmap` length for guarded stacks: `stacksz + 0x1000`.
pub const GUARDED_STACK_MAP_LEN: usize = GUEST_STACK_SIZE + GUARD_SIZE;

/// Handler scratch stack size (`hostcall.c:1401`); no guard page.
/// `run_guest_fn2` re-states the same literal at :1410.
pub const HANDLER_STACK_SIZE: usize = GUEST_STACK_SIZE;
pub const HANDLER_STACK_SIZE_U64: u64 = GUEST_STACK_SIZE_U64;

/// IMP scratch stack size (`hostcall.c:468,470,473`); no guard page.
pub const IMP_STACK_SIZE: usize = GUEST_STACK_SIZE;
pub const IMP_STACK_SIZE_U64: u64 = GUEST_STACK_SIZE_U64;

/// Bytes reserved below each IMP frame for the next nested level:
/// `tl_guestcall_sp_cursor = newsp - 128*1024` (`hostcall.c:478`).
pub const IMP_NESTED_RESERVE: u64 = 128 * 1024;

/// IMP frame size: stack bytes live at the 512 bytes below the cursor
/// (`(base - 512) & ~15`, copy clamped to 512; `hostcall.c:476,480`).
pub const IMP_FRAME_BYTES: u64 = 512;

/// Low-water mark: a frame with `newsp < g_imp_stack + 1024*1024`
/// resets to the top instead (`hostcall.c:477`, strict `<`).
pub const IMP_LOW_WATER_OFFSET: u64 = 1024 * 1024;

/// 16-byte stack alignment used by every SP computation (`& ~15ULL`).
pub const STACK_ALIGN_MASK: u64 = !15;

/// Main-stack `mmap` failure exit (`main.c:133` returns 126 after
/// `perror("tl-run: stack mmap")`).
pub const EXIT_STACK_MMAP: c_int = 126;

// `PROT_*` / `MAP_*` from `<sys/mman.h>` on the macOS host (linux
// `MAP_ANON` differs; everything else used here agrees) — as slice 37.
pub const PROT_NONE: c_int = 0;
pub const PROT_READ: c_int = 0x1;
pub const PROT_WRITE: c_int = 0x2;
pub const MAP_PRIVATE: c_int = 0x0002;
#[cfg(target_os = "macos")]
pub const MAP_ANON: c_int = 0x1000;
#[cfg(not(target_os = "macos"))]
pub const MAP_ANON: c_int = 0x20;

/// `MAP_FAILED`: `(void *)-1`.
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    /// `memory.c:31` (slice 56): register `[lo, hi)` as a guest region.
    fn add_region(lo: u64, hi: u64);
    /// `interp.c` (`tl.h:64`): run the guest interpreter on `cpu`.
    fn run_interp() -> c_int;
    /// `hostcall.c` (`tl.h:92`): run pending guest TLV destructors.
    fn drain_tlv_dtors();
    /// `memory.c:181` (slice 54): conditional PAC strip. C exports only
    /// this name; `strip_pac` (`tl.h:58`) is an inline over it.
    fn strip_pac_impl(a: u64) -> u64;
    fn getenv(name: *const c_char) -> *mut c_char;
    fn perror(s: *const c_char);
    fn free(p: *mut c_void);
}

/// Port of the `tl.h:58` inline: `strip_pac` forwards to `strip_pac_impl`.
fn strip_pac(a: u64) -> u64 {
    // SAFETY: plain integer in/out, exactly as the C inline forwards.
    unsafe { strip_pac_impl(a) }
}

// ---------------------------------------------------------------------------
// CPU mirror (tl.h:61, interp.c:4) — slice-local until TODO 1 unification.
// Layout/names follow slice 54. Short borrows only: never hold the
// RefCell across `run_interp`, so nested guest calls (IMP re-entry via
// a host call inside the interpreter) cannot panic on a double borrow —
// C's plain global has no such constraint.
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (`V` renamed `v_overflow`, the C `v[32][2]` renamed `simd`).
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
    /// Mirrors `_Thread_local unsigned char *g_imp_stack = NULL`
    /// (`hostcall.c:464`): lazily `mmap`ed 8 MiB IMP scratch stack,
    /// never unmapped. Holds `MAP_FAILED` only transiently — the
    /// failure path resets it to null (contrast the handler stack).
    static G_IMP_STACK: Cell<*mut u8> = Cell::new(ptr::null_mut());
    /// Mirrors `_Thread_local uint64_t tl_guestcall_sp_cursor = 0`
    /// (`hostcall.c:463`): next-free cursor into `G_IMP_STACK`;
    /// 0 means "seed from top" on the next `guest_call_imp_regs`.
    static TL_GUESTCALL_SP_CURSOR: Cell<u64> = Cell::new(0);
    /// Mirrors `_Thread_local unsigned char *g_handler_stack = NULL`
    /// (`hostcall.c:1394`). Stores the raw `mmap` result including
    /// `MAP_FAILED` — see the poison quirk in the header.
    static G_HANDLER_STACK: Cell<*mut u8> = Cell::new(ptr::null_mut());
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

fn cpu_snapshot() -> Cpu {
    CPU.with(|cpu| *cpu.borrow())
}

fn cpu_with<R>(f: impl FnOnce(&mut Cpu) -> R) -> R {
    CPU.with(|cpu| f(&mut cpu.borrow_mut()))
}

// ---------------------------------------------------------------------------
// Pure address arithmetic (the formulas of the four sites, testable
// without libc). `base` is a host pointer taken as `uint64_t`, as in C.
// ---------------------------------------------------------------------------

/// `main.c:135-136` unmasked top: `(stk + 0x1000 + stacksz)` — i.e.
/// `base + GUARDED_STACK_MAP_LEN` with no alignment step.
pub const fn guarded_stack_top_sp(base: u64) -> u64 {
    base.wrapping_add(GUARDED_STACK_MAP_LEN as u64)
}

/// `hostcall.c:2203` thread top: the same address `& ~15ULL`.
pub const fn thread_stack_sp(base: u64) -> u64 {
    guarded_stack_top_sp(base) & STACK_ALIGN_MASK
}

/// `hostcall.c:1410`: `(g_handler_stack + 8 MiB) & ~15ULL`, recomputed
/// from the raw slot on every `run_guest_fn2` call. With the poisoned
/// `MAP_FAILED` slot this wraps to a small garbage SP, exactly as C
/// (see header/TODO 5); the arithmetic here stays total via wrapping.
pub const fn handler_stack_sp(base: u64) -> u64 {
    base.wrapping_add(HANDLER_STACK_SIZE_U64) & STACK_ALIGN_MASK
}

/// `hostcall.c:473`: `(g_imp_stack + 8 MiB) & ~15ULL`.
pub const fn imp_stack_top(base: u64) -> u64 {
    base.wrapping_add(IMP_STACK_SIZE_U64) & STACK_ALIGN_MASK
}

/// Region registered for a guarded stack: `[base, base + map_len)`,
/// guard page included (`main.c:135`, `hostcall.c:2201`).
pub const fn guarded_region(base: u64) -> (u64, u64) {
    (base, base.wrapping_add(GUARDED_STACK_MAP_LEN as u64))
}

/// Region registered for the guard-free 8 MiB stacks
/// (`hostcall.c:470` IMP, `:1403` handler): exactly `[base, base+8MiB)`.
pub const fn scratch_region(base: u64, size: u64) -> (u64, u64) {
    (base, base.wrapping_add(size))
}

/// One IMP frame placement (`hostcall.c:473-478`):
/// - `restore_cursor` is C's `base` variable: the cursor on entry,
///   with the `0 -> top` seeding applied. It is restored verbatim on
///   return, even when the low-water reset fired.
/// - `sp` (`newsp`) is `(cursor - 512) & ~15`, or `(top - 512) & ~15`
///   when that would fall below `stack_base + 1 MiB` (strict `<`).
/// - `next_cursor` is `sp - 128 KiB`, where the next nested call starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImpFrame {
    pub sp: u64,
    pub restore_cursor: u64,
    pub next_cursor: u64,
}

pub const fn imp_frame_for(stack_base: u64, cursor: u64) -> ImpFrame {
    let top = imp_stack_top(stack_base);
    let saved_cursor = if cursor == 0 { top } else { cursor };
    let mut newsp = saved_cursor.wrapping_sub(IMP_FRAME_BYTES) & STACK_ALIGN_MASK;
    if newsp < stack_base.wrapping_add(IMP_LOW_WATER_OFFSET) {
        // C also assigns `tl_guestcall_sp_cursor = top` here, but the
        // very next statement overwrites it with `newsp - 128 KiB`, so
        // only the frame placement is observable.
        newsp = top.wrapping_sub(IMP_FRAME_BYTES) & STACK_ALIGN_MASK;
    }
    ImpFrame {
        sp: newsp,
        restore_cursor: saved_cursor,
        next_cursor: newsp.wrapping_sub(IMP_NESTED_RESERVE),
    }
}

/// Stack-bytes copy length (`hostcall.c:479-482`): nothing when the
/// buffer is null (`stackbytes == NULL`) or `stacksz <= 0`, otherwise
/// `min(stacksz, 512)`. In the Rust port the slice length plays the
/// role of C's `stacksz` (all callers pass exact lengths: 512, `nsb`
/// already clamped to <= 512, or NULL/0).
pub const fn imp_copy_len(has_bytes: bool, stacksz: i32) -> usize {
    if !has_bytes || stacksz <= 0 {
        0
    } else if stacksz as u64 > IMP_FRAME_BYTES {
        IMP_FRAME_BYTES as usize
    } else {
        stacksz as usize
    }
}

// ---------------------------------------------------------------------------
// Guarded main/thread stacks (main.c:130-136, hostcall.c:2197-2203)
// ---------------------------------------------------------------------------

/// A live guarded mapping: `[base, base + map_len)` RW except the low
/// guard page, registered as one guest region (guard included).
/// No `Drop`: lifetimes mirror C explicitly — the main stack is never
/// unmapped, a thread stack is released by [`GuestStack::munmap`] at
/// thread exit. (See header.)
pub struct GuestStack {
    base: *mut u8,
    map_len: usize,
}

impl GuestStack {
    /// `mmap` base (the guard page address).
    pub fn base_addr(&self) -> u64 {
        self.base as usize as u64
    }

    /// Total mapping length, `stacksz + 0x1000`.
    pub fn map_len(&self) -> usize {
        self.map_len
    }

    /// Registered guest region `[lo, hi)`, guard page included.
    pub fn region(&self) -> (u64, u64) {
        guarded_region(self.base_addr())
    }

    /// First usable byte, just above the guard page.
    pub fn usable_base(&self) -> u64 {
        self.base_addr().wrapping_add(PAGE_SIZE_U64)
    }

    /// Initial SP, main-stack formula (unmasked, `main.c:136`).
    pub fn top_sp(&self) -> u64 {
        guarded_stack_top_sp(self.base_addr())
    }

    /// Initial SP, thread formula (`& ~15`, `hostcall.c:2203`).
    pub fn aligned_top_sp(&self) -> u64 {
        thread_stack_sp(self.base_addr())
    }

    /// Thread-exit teardown (`hostcall.c:2214`): unchecked
    /// `munmap(base, map_len)`. Deliberately no `remove_region_range`
    /// — the C registry slot leaks (header/TODO 3).
    pub fn munmap(&self) {
        // SAFETY: `base`/`map_len` are this mapping's own `mmap`
        // result, still live (caller unmaps exactly once at exit).
        unsafe {
            let _ = munmap(self.base.cast::<c_void>(), self.map_len);
        }
    }
}

/// Shared core of both guarded sites, in C order:
/// `mmap(NULL, 8MiB + 0x1000, RW, ANON|PRIVATE, -1, 0)` -> on
/// `MAP_FAILED` `None` -> unchecked `mprotect(first page, PROT_NONE)`
/// -> `add_region(base, base + map_len)`.
fn alloc_guarded_guest_stack() -> Option<GuestStack> {
    // SAFETY: constant arguments mirroring C; result is a fresh
    // `GUARDED_STACK_MAP_LEN` anonymous RW mapping or `MAP_FAILED`.
    let stk = unsafe {
        mmap(
            ptr::null_mut(),
            GUARDED_STACK_MAP_LEN,
            PROT_READ | PROT_WRITE,
            MAP_ANON | MAP_PRIVATE,
            -1,
            0,
        )
    } as *mut u8;
    if stk == MAP_FAILED as *mut u8 {
        return None;
    }
    // SAFETY: page-aligned fresh mapping; first page exists. The
    // result is ignored exactly as in C (guard may stay RW).
    unsafe {
        let _ = mprotect(stk.cast::<c_void>(), PAGE_SIZE, PROT_NONE);
    }
    let (lo, hi) = guarded_region(stk as usize as u64);
    // SAFETY: plain integers; `add_region` only records the range.
    unsafe { add_region(lo, hi) };
    Some(GuestStack {
        base: stk,
        map_len: GUARDED_STACK_MAP_LEN,
    })
}

/// `run_mode` main stack (`main.c:131-136`): on `MAP_FAILED`,
/// `perror("tl-run: stack mmap")` and `Err(126)` (`EXIT_STACK_MMAP`).
/// The caller builds the argv/envp layout descending from
/// `stack.top_sp()` (`main.c:137-164`, out of scope — TODO 4).
pub fn alloc_main_guest_stack() -> Result<GuestStack, c_int> {
    match alloc_guarded_guest_stack() {
        Some(stack) => Ok(stack),
        None => {
            // SAFETY: static NUL-terminated message, as C's literal.
            unsafe {
                perror(b"tl-run: stack mmap\0".as_ptr().cast::<c_char>());
            }
            Err(EXIT_STACK_MMAP)
        }
    }
}

/// `guest_thread_entry` stack (`hostcall.c:2197-2201`): identical
/// mapping, but failure is silent — `None` maps to C's `return NULL`
/// (before any `ctx` field is touched; the ctx is not freed either).
pub fn alloc_thread_guest_stack() -> Option<GuestStack> {
    alloc_guarded_guest_stack()
}

// ---------------------------------------------------------------------------
// Handler scratch stack (hostcall.c:1394,1399-1417)
// ---------------------------------------------------------------------------

/// Current raw handler-stack slot (`NULL`, a live mapping, or the
/// poisoned `MAP_FAILED` sentinel after a failed first `mmap`).
pub fn handler_stack_slot() -> *mut u8 {
    G_HANDLER_STACK.with(|slot| slot.get())
}

/// Port of `ensure_handler_stack` (`hostcall.c:1399-1405`), poison
/// included: a non-null slot (even `MAP_FAILED`) returns true at once;
/// otherwise `mmap` 8 MiB RW (no guard page), `add_region` only on
/// success, and report whether this attempt succeeded. Unlike the IMP
/// stack, a failed slot is *not* reset to null (header/TODO 5).
pub fn ensure_handler_stack() -> bool {
    G_HANDLER_STACK.with(|slot| {
        if !slot.get().is_null() {
            return true;
        }
        // SAFETY: constants as in C; result stored raw, `MAP_FAILED`
        // sentinel included, exactly like the C assignment.
        let p = unsafe {
            mmap(
                ptr::null_mut(),
                HANDLER_STACK_SIZE,
                PROT_READ | PROT_WRITE,
                MAP_ANON | MAP_PRIVATE,
                -1,
                0,
            )
        } as *mut u8;
        slot.set(p);
        if p != MAP_FAILED as *mut u8 {
            let base = p as usize as u64;
            let (lo, hi) = scratch_region(base, HANDLER_STACK_SIZE_U64);
            // SAFETY: plain integers; records the 8 MiB range.
            unsafe { add_region(lo, hi) };
        }
        p != MAP_FAILED as *mut u8
    })
}

/// SP `run_guest_fn2` installs: top of the current handler slot.
/// Poisoned slot wraps per [`handler_stack_sp`] — preserved, see TODO 5.
pub fn handler_stack_current_sp() -> u64 {
    handler_stack_sp(handler_stack_slot() as usize as u64)
}

/// Port of `run_guest_fn2` (`hostcall.c:1406-1416`): ensure the handler
/// stack (0 on first-attempt failure), snapshot the whole CPU, zero it,
/// set `sp` to the handler top (same top on every, even nested, call),
/// `pc = fn`, `x0 = a0`, `x1 = a1`, `x30 = 0`, run, return `x0` as
/// `i64`, then restore the saved CPU *completely* (no output patching,
/// no `pc` fixup — contrast [`guest_call_imp_regs`]).
pub fn run_guest_fn2(fn_addr: u64, a0: u64, a1: u64) -> i64 {
    if !ensure_handler_stack() {
        return 0;
    }
    let saved = cpu_snapshot();
    let sp = handler_stack_current_sp();
    cpu_with(|cpu| {
        *cpu = Cpu::new();
        cpu.sp = sp;
        cpu.pc = fn_addr;
        cpu.x[0] = a0;
        cpu.x[1] = a1;
        cpu.x[30] = 0;
    });
    // SAFETY: C entry point; operates on the (to-be-unified, TODO 1)
    // CPU storage. No borrow is held across the call (re-entry safe).
    let _ = unsafe { run_interp() };
    cpu_with(|cpu| {
        let r = cpu.x[0] as i64;
        *cpu = saved;
        r
    })
}

/// Port of `run_guest_handler` (`hostcall.c:1417`): the one-arg form
/// used by atexit/TLV draining.
pub fn run_guest_handler(fn_addr: u64, arg: u64) {
    let _ = run_guest_fn2(fn_addr, arg, 0);
}

// ---------------------------------------------------------------------------
// IMP nested-call stack (hostcall.c:463-501)
// ---------------------------------------------------------------------------

/// Raw IMP stack slot (`NULL` until the first successful call).
pub fn imp_stack_slot() -> *mut u8 {
    G_IMP_STACK.with(|slot| slot.get())
}

/// Current nested-call cursor (0 = unseeded; seeded to the top lazily
/// inside [`guest_call_imp_regs`], as in C).
pub fn imp_sp_cursor() -> u64 {
    TL_GUESTCALL_SP_CURSOR.with(|c| c.get())
}

/// Lazy IMP allocation (`hostcall.c:467-471`): a non-null slot is
/// reused; otherwise `mmap` 8 MiB RW (no guard page). On `MAP_FAILED`
/// the slot is reset to `NULL` (next call retries) and false is
/// returned — the mirror image of the handler stack's poison.
fn ensure_imp_stack() -> bool {
    G_IMP_STACK.with(|slot| {
        if !slot.get().is_null() {
            return true;
        }
        // SAFETY: constants as in C; result checked before any use.
        let p = unsafe {
            mmap(
                ptr::null_mut(),
                IMP_STACK_SIZE,
                PROT_READ | PROT_WRITE,
                MAP_ANON | MAP_PRIVATE,
                -1,
                0,
            )
        } as *mut u8;
        if p == MAP_FAILED as *mut u8 {
            slot.set(ptr::null_mut());
            return false;
        }
        slot.set(p);
        let base = p as usize as u64;
        let (lo, hi) = scratch_region(base, IMP_STACK_SIZE_U64);
        // SAFETY: plain integers; records the 8 MiB range.
        unsafe { add_region(lo, hi) };
        true
    })
}

/// C `printf("%#llx", v)`: lowercase `0x…`, but plain `0` for zero.
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// Port of `guest_call_imp_regs` (`hostcall.c:465-501`) — the nested
/// cursor is the point of this slice; the register marshaling around
/// it is ported in C order:
///
/// 1. `imp == 0` -> false, before any allocation; IMP `mmap` failure
///    -> false with CPU and cursor untouched (slot reset for retry).
/// 2. Frame placement via [`imp_frame_for`]; the cursor is advanced
///    to `next_cursor` *before* the stack-bytes copy, as in C.
/// 3. Copy `min(stacksz, 512)` bytes to `[sp, sp+512)`. `gp`/`fp` are
///    the C arrays (`None` = null pointer -> registers stay zero from
///    the CPU zeroing); `gp[0]` is then overridden by `recv`.
///    Precondition (from C callers): `Some` slices hold 8 entries.
/// 4. Zero the CPU, install `x0..x7`/`v0..v7`/`x8`, `pc = imp`,
///    `x30 = 0`, `sp = frame.sp`; run the interpreter.
/// 5. Restore cursor to `frame.restore_cursor` and the saved CPU,
///    patch back only `x0`, `x1`, `v0`, `v1`, trace under
///    `TL_TRACE_DL` if `rc != 0`, and set
///    `pc = strip_pac(cpu.x[30])` — `x30` of the *restored* CPU, i.e.
///    the caller's return address, as C does at :499.
///
/// Returns C's `1` (called) / `0` (early-out) as `bool`.
pub fn guest_call_imp_regs(
    imp: u64,
    recv: u64,
    gp: Option<&[u64]>,
    fp: Option<&[u128]>,
    stackbytes: Option<&[u8]>,
    x8: u64,
) -> bool {
    if imp == 0 {
        return false;
    }
    if !ensure_imp_stack() {
        return false;
    }
    let stack_base = imp_stack_slot() as usize as u64;
    let saved = cpu_snapshot();

    let cursor = TL_GUESTCALL_SP_CURSOR.with(|c| c.get());
    let frame = imp_frame_for(stack_base, cursor);
    // C: `tl_guestcall_sp_cursor = newsp - 128*1024` before the copy.
    TL_GUESTCALL_SP_CURSOR.with(|c| c.set(frame.next_cursor));

    let stacksz = stackbytes.map_or(0, |b| b.len()) as i32;
    let cp = imp_copy_len(stackbytes.is_some(), stacksz);
    if cp > 0 {
        let bytes = stackbytes.expect("cp > 0 implies Some");
        // SAFETY: `frame.sp` lies inside the live IMP mapping with a
        // full 512-byte frame below the cursor (placement logic) and
        // `cp <= 512`; `bytes` holds at least `cp` readable bytes.
        unsafe {
            ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                frame.sp as usize as *mut u8,
                cp,
            );
        }
    }

    cpu_with(|cpu| {
        *cpu = Cpu::new();
        if let Some(g) = gp {
            debug_assert!(g.len() >= 8, "C reads gp[0..8] unconditionally");
            for (slot, val) in cpu.x[..8].iter_mut().zip(g.iter()) {
                *slot = *val;
            }
        }
        cpu.x[0] = recv;
        if let Some(f) = fp {
            debug_assert!(f.len() >= 8, "C reads fp[0..8] unconditionally");
            for i in 0..8 {
                cpu.simd[i][0] = f[i] as u64;
                cpu.simd[i][1] = (f[i] >> 64) as u64;
            }
        }
        cpu.x[8] = x8;
        cpu.pc = imp;
        cpu.x[30] = 0;
        cpu.sp = frame.sp;
    });
    // SAFETY: C entry point; no CPU borrow held across it, so a nested
    // `guest_call_imp_regs` re-entered from inside the interpreter
    // (host msgSend forwarding) borrows freely, as with C's global.
    let rc = unsafe { run_interp() };

    // Read outputs, restore the saved CPU (cursor too), patch back
    // x0/x1/v0/v1, then resume at the restored caller's LR (:493-499).
    TL_GUESTCALL_SP_CURSOR.with(|c| c.set(frame.restore_cursor));
    cpu_with(|cpu| {
        let out = (cpu.x[0], cpu.x[1], cpu.simd[0], cpu.simd[1]);
        *cpu = saved;
        cpu.x[0] = out.0;
        cpu.x[1] = out.1;
        cpu.simd[0] = out.2;
        cpu.simd[1] = out.3;
        cpu.pc = strip_pac(cpu.x[30]);
    });
    if rc != 0 {
        // SAFETY: static NUL-terminated name; presence (even empty
        // value) is all C tests: `rc!=0 && getenv("TL_TRACE_DL")`.
        let traced = unsafe { getenv(b"TL_TRACE_DL\0".as_ptr().cast::<c_char>()) };
        if !traced.is_null() {
            eprintln!("tl-run: guest IMP {} rc={}", c_hex(imp), rc);
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Guest thread entry (hostcall.c:220-231, 2195-2218)
// ---------------------------------------------------------------------------

/// Mirror of `ThreadCtx` (`hostcall.c:220-225`): `pthread_t host`
/// (opaque pointer on darwin), guest start/arg/retval, `detached` flag,
/// intrusive `next` link. Allocated by the `pthread_create` site
/// (context only, TODO 6) and freed by join / detached exit, as in C.
#[repr(C)]
pub struct ThreadCtx {
    pub host: *mut c_void,
    pub guest_start: u64,
    pub arg: u64,
    pub retval: u64,
    pub detached: c_int,
    pub next: *mut ThreadCtx,
}
unsafe impl Send for ThreadCtx {}
unsafe impl Sync for ThreadCtx {}

/// Mirror of the `g_threads` list (`hostcall.c:226`; the C
/// `g_threads_lock` at :227 becomes this `Mutex` until TODO 1/6).
static G_THREADS: Mutex<usize> = Mutex::new(0);

/// Lock without poisoning: C's mutex has no failure path, so a Rust
/// panic while holding it (none in this path) must not change exit
/// behaviour either.
fn threads_lock() -> std::sync::MutexGuard<'static, usize> {
    G_THREADS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Port of `thread_map_remove_locked` (`hostcall.c:228-231`): unlinks
/// `ctx` from the list; the caller must hold the threads lock.
/// # Safety: the list and all its nodes must be valid `ThreadCtx`s.
#[allow(unused_unsafe)]
unsafe fn thread_map_remove_locked(list: &mut *mut ThreadCtx, ctx: *mut ThreadCtx) {
    // SAFETY: caller guarantees the list invariant above.
    unsafe {
        let mut pp = list;
        while !(*pp).is_null() {
            if *pp == ctx {
                *pp = (**pp).next;
                return;
            }
            pp = &mut (**pp).next;
        }
    }
}

/// Port of `guest_thread_entry` (`hostcall.c:2195-2218`), stack
/// lifecycle in C order: guarded 8 MiB allocation (failure -> null
/// return, ctx untouched and unfreed) -> zeroed CPU with masked top
/// SP, `pc = guest_start`, `x0 = arg`, `x30 = 0` -> `run_interp` ->
/// `ctx.retval = x0` -> `drain_tlv_dtors` (runs on the handler stack,
/// still with this stack mapped) -> under the threads lock, if
/// detached unlink from the map -> unchecked `munmap` (no
/// `remove_region_range`, TODO 3) -> return `retval` as a pointer,
/// freeing `ctx` first iff detached.
///
/// # Safety (C contract): `arg` is a live, `calloc`ed `ThreadCtx`
/// from the `pthread_create` site; it is dereferenced unchecked
/// exactly as in C once the stack exists.
pub extern "C" fn guest_thread_entry(arg: *mut c_void) -> *mut c_void {
    let ctx = arg as *mut ThreadCtx;
    let Some(stack) = alloc_thread_guest_stack() else {
        return ptr::null_mut();
    };
    // SAFETY: per the C contract above; `guest_start`/`arg` are read
    // once, after the stack exists, as in C.
    let (guest_start, guest_arg) = unsafe { ((*ctx).guest_start, (*ctx).arg) };
    cpu_with(|cpu| {
        *cpu = Cpu::new();
        cpu.sp = stack.aligned_top_sp();
        cpu.pc = guest_start;
        cpu.x[0] = guest_arg;
        cpu.x[30] = 0;
    });
    // SAFETY: C entry point; no CPU borrow held across it.
    let _ = unsafe { run_interp() };
    let retval = cpu_with(|cpu| cpu.x[0]);
    // SAFETY: ctx live per contract; retval stored before dtors run
    // (dtors may clobber cpu.x0, which C ignores here).
    unsafe {
        (*ctx).retval = retval;
    }
    // SAFETY: C entry point; drains this thread's TLV dtors.
    unsafe { drain_tlv_dtors() };

    let should_free = {
        let mut list = threads_lock();
        let mut head = *list as *mut ThreadCtx;
        // SAFETY: ctx live per contract.
        let detached = unsafe { (*ctx).detached != 0 };
        if detached {
            // SAFETY: lock held; list invariant holds.
            unsafe { thread_map_remove_locked(&mut head, ctx) };
            *list = head as usize;
        }
        detached
    };
    stack.munmap();
    // SAFETY: ctx still live (freed below only when detached); C reads
    // `retval` into `rv` after `munmap` and before the conditional free.
    let rv = unsafe { (*ctx).retval } as usize as *mut c_void;
    if should_free {
        // SAFETY: `calloc`ed ctx owned by this path when detached.
        unsafe { free(ctx.cast::<c_void>()) };
    }
    rv
}

// ---------------------------------------------------------------------------
// Tests: pure arithmetic only (no libc/extern calls). The wrappers
// above need the C registry/interpreter linked and are exercised at
// integration (see TODOs); every formula they use is pinned here.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x1_0000_0000;

    #[test]
    fn guarded_main_and_thread_sp_formulas() {
        // Main: unmasked stk + 0x1000 + stacksz. Thread: same & ~15.
        assert_eq!(guarded_stack_top_sp(BASE), BASE + 0x801_000);
        assert_eq!(thread_stack_sp(BASE), BASE + 0x801_000);
        // Synthetic unaligned base separates the two C formulas.
        assert_eq!(guarded_stack_top_sp(BASE + 8), BASE + 8 + 0x801_000);
        assert_eq!(thread_stack_sp(BASE + 8), BASE + 0x801_000);
        assert_eq!(GUARDED_STACK_MAP_LEN, 0x801_000);
    }

    #[test]
    fn guarded_region_includes_guard_page() {
        let (lo, hi) = guarded_region(BASE);
        assert_eq!((lo, hi), (BASE, BASE + 0x801_000));
        // Usable stack starts one page above the registered low end.
        assert_eq!(lo + PAGE_SIZE_U64, BASE + 0x1000);
        assert_eq!(hi - (lo + PAGE_SIZE_U64), GUEST_STACK_SIZE_U64);
    }

    #[test]
    fn guest_stack_accessors_on_synthetic_base() {
        let stack = GuestStack {
            base: (BASE + 8) as usize as *mut u8,
            map_len: GUARDED_STACK_MAP_LEN,
        };
        assert_eq!(stack.base_addr(), BASE + 8);
        assert_eq!(stack.region(), (BASE + 8, BASE + 8 + 0x801_000));
        assert_eq!(stack.usable_base(), BASE + 8 + 0x1000);
        assert_eq!(stack.top_sp(), BASE + 8 + 0x801_000);
        assert_eq!(stack.aligned_top_sp(), BASE + 0x801_000);
    }

    #[test]
    fn handler_and_imp_top_mask_to_16() {
        // 8 MiB stacks: top is already 16-aligned for aligned bases.
        assert_eq!(handler_stack_sp(BASE), BASE + 0x800_000);
        assert_eq!(imp_stack_top(BASE), BASE + 0x800_000);
        assert_eq!(handler_stack_sp(BASE + 0xFFF), BASE + 0x800_000);
        assert_eq!(imp_stack_top(BASE + 7), BASE + 0x800_000);
        // Guard-free regions are exactly the 8 MiB mapping.
        assert_eq!(
            scratch_region(BASE, HANDLER_STACK_SIZE_U64),
            (BASE, BASE + 0x800_000)
        );
    }

    #[test]
    fn handler_poisoned_slot_wraps_like_c() {
        // g_handler_stack == (unsigned char *)-1 after a failed mmap:
        // (u64::MAX + 8MiB) & ~15 wraps, exactly as hostcall.c:1410.
        assert_eq!(handler_stack_sp(u64::MAX), 0x7F_FFF0);
    }

    #[test]
    fn imp_first_frame_seeds_cursor_to_top() {
        let top = BASE + 0x800_000;
        let f = imp_frame_for(BASE, 0);
        assert_eq!(f.sp, top - 512);
        assert_eq!(f.restore_cursor, top, "0 seeds to top (hostcall.c:474)");
        assert_eq!(f.next_cursor, top - 512 - 128 * 1024);
        // top is 16-aligned, so the frame SP needs no masking here.
        assert_eq!(f.sp & 15, 0);
    }

    #[test]
    fn imp_nested_frames_descend_by_reserve_plus_frame() {
        let f1 = imp_frame_for(BASE, 0);
        let f2 = imp_frame_for(BASE, f1.next_cursor);
        assert_eq!(f2.restore_cursor, f1.next_cursor);
        assert_eq!(f2.sp, f1.next_cursor - 512);
        assert_eq!(f2.next_cursor, f2.sp - 128 * 1024);
        // Each level consumes 128 KiB reserve + 512 frame bytes.
        assert_eq!(f1.sp - f2.sp, 128 * 1024 + 512);
        // Every frame/restore stays inside the 8 MiB mapping.
        for f in [f1, f2] {
            assert!(f.sp >= BASE && f.sp + 512 <= BASE + 0x800_000);
        }
    }

    #[test]
    fn imp_frame_sp_is_masked_to_16() {
        let top = BASE + 0x800_000;
        // Cursor 7 bytes below top: (cursor - 512) lands unaligned.
        let f = imp_frame_for(BASE, top - 7);
        assert_eq!(f.sp, (top - 7 - 512) & !15u64);
        assert_eq!(f.restore_cursor, top - 7);
        assert_eq!(f.next_cursor, f.sp - 128 * 1024);
    }

    #[test]
    fn imp_low_water_boundary_is_strict() {
        let top = BASE + 0x800_000;
        // newsp == base + 1 MiB exactly: NOT below the mark, no reset.
        let cursor = BASE + IMP_LOW_WATER_OFFSET + 512;
        let f = imp_frame_for(BASE, cursor);
        assert_eq!(f.sp, BASE + IMP_LOW_WATER_OFFSET);
        assert_eq!(f.restore_cursor, cursor);
        // One step lower: newsp < base + 1 MiB -> reset to top frame,
        // but restore_cursor remains the pre-reset cursor (C `base`).
        let cursor = BASE + IMP_LOW_WATER_OFFSET + 256;
        let f = imp_frame_for(BASE, cursor);
        assert_eq!(f.sp, top - 512);
        assert_eq!(f.restore_cursor, cursor);
        assert_eq!(f.next_cursor, top - 512 - 128 * 1024);
    }

    #[test]
    fn imp_cursor_exhaustion_resets_to_top_within_bounds() {
        // Walk the cursor like nested calls do; the reset must fire
        // after ~55 levels (7 MiB usable / (128 KiB + 512)) and every
        // frame must stay inside [base + 1 MiB, top - 512].
        let top = BASE + 0x800_000;
        let mut cursor = 0u64;
        let mut first_sp = None;
        let mut reset_at = None;
        for level in 0..200 {
            let f = imp_frame_for(BASE, cursor);
            assert!(f.sp >= BASE + IMP_LOW_WATER_OFFSET, "level {level}");
            assert!(f.sp <= top - 512, "level {level}");
            assert_eq!(f.sp & 15, 0, "level {level}");
            if level == 0 {
                first_sp = Some(f.sp);
            } else if f.sp == first_sp.unwrap() {
                reset_at = Some(level);
                break;
            }
            cursor = f.next_cursor;
        }
        let reset_at = reset_at.expect("cursor must reset to top");
        assert!((50..=60).contains(&reset_at), "reset at level {reset_at}");
    }

    #[test]
    fn imp_copy_len_clamps_like_c() {
        assert_eq!(imp_copy_len(true, 512), 512);
        assert_eq!(imp_copy_len(true, 600), 512, "hostcall.c:480 clamp");
        assert_eq!(imp_copy_len(true, 7), 7);
        assert_eq!(imp_copy_len(true, 0), 0);
        assert_eq!(imp_copy_len(true, -1), 0, "stacksz > 0 guard");
        assert_eq!(imp_copy_len(false, 512), 0, "NULL stackbytes");
    }

    #[test]
    fn thread_map_remove_unlinks_only_the_target() {
        // Box::leak stands in for the pthread_create site's calloc.
        let a = Box::leak(Box::new(ThreadCtx {
            host: ptr::null_mut(),
            guest_start: 0,
            arg: 0,
            retval: 0,
            detached: 0,
            next: ptr::null_mut(),
        })) as *mut ThreadCtx;
        let b = Box::leak(Box::new(ThreadCtx {
            host: ptr::null_mut(),
            guest_start: 0,
            arg: 0,
            retval: 0,
            detached: 0,
            next: a,
        })) as *mut ThreadCtx;
        let mut list = b;
        // SAFETY: both nodes leaked above; list invariant holds.
        unsafe { thread_map_remove_locked(&mut list, b) };
        assert_eq!(list, a);
        // SAFETY: a is still linked and leak-alive.
        unsafe { thread_map_remove_locked(&mut list, a) };
        assert!(list.is_null());
        // Removing an absent node is a no-op, as in C.
        // SAFETY: same leaked nodes; a.next already null-terminated.
        unsafe { thread_map_remove_locked(&mut list, a) };
        assert!(list.is_null());
    }

    #[test]
    fn c_hex_matches_printf_hash_llx() {
        assert_eq!(c_hex(0), "0");
        assert_eq!(c_hex(0x1000), "0x1000");
        assert_eq!(c_hex(0xDEAD_BEEF), "0xdeadbeef");
    }
}
