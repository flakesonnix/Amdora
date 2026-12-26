//! Slice 77 — calling guest code from host code: `run_guest_fn2` and the
//! IMP-call path (`guest_call_imp_regs` / `guest_call_imp`).
//!
//! C sources ported:
//! - `src/hostcall.c:463-509` — the per-thread IMP stack globals
//!   `tl_guestcall_sp_cursor` / `g_imp_stack`, `guest_call_imp_regs`
//!   (lw. 465-501) and `guest_call_imp` (lw. 502-509).
//! - `src/hostcall.c:1394,1399-1416` — `g_handler_stack`,
//!   `ensure_handler_stack` and `run_guest_fn2` (non-static; declared
//!   `src/tl.h:89`).
//! - `src/tl.h:61-64` — `Cpu` layout, the `_Thread_local Cpu cpu`
//!   declaration (defined `src/interp.c:4`) and `run_interp`.
//! - `src/tl.h:51,56-58` + `src/memory.c:181` — `add_region` and
//!   `strip_pac`/`strip_pac_impl`, referenced only: both stay C-owned
//!   and are called through the extern block below, exactly as C calls
//!   them. `run_interp` is likewise C-owned here; see TODOs for the
//!   interpreter seam.
//! - Call-site context only (not ported): `run_guest_handler`
//!   (`hostcall.c:1417`), the atexit/qsort/init callers of
//!   `run_guest_fn2` (`hostcall.c:1435,1463,1750,1786`), and the
//!   `guest_call_imp` callers in the ObjC runtime paths
//!   (`hostcall.c:875,1084,1164,1172,1623,1995`).
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - Both entry points zero the whole `Cpu`, save it beforehand
//!   (`Cpu saved`), and restore it wholesale afterwards. Flags, `sp`,
//!   `pc` and all registers come back from the save; nothing the guest
//!   wrote survives except where noted below.
//! - Both set `x30 = 0` as the return-address sentinel: the interpreter
//!   stops when `pc == 0` (`interp.c:74`), which a guest `RET` to LR=0
//!   reaches. `run_guest_fn2` discards `run_interp`'s return code and
//!   returns the guest's `x0` as `i64` (0 if the handler stack cannot
//!   be ensured, with `Cpu` untouched in that case).
//! - `run_guest_fn2` uses a shared (per-thread, but not cursor-managed)
//!   handler stack: every call runs at the 16-byte-aligned top of the
//!   same 8 MiB mapping, so a nested call clobbers the outer guest
//!   frame's stack memory (the outer `Cpu`, including `sp`, is still
//!   restored). There is no per-call reserve and no stack-arg copy.
//! - `guest_call_imp_regs` uses the per-thread IMP stack cursor: the
//!   frame is `(cursor - 512) & ~15`, the cursor then advances by a
//!   further 128 KiB reserve (`newsp - 128*1024`, stored *before*
//!   `run_interp` runs, so a nested IMP call allocates below this
//!   frame), and the cursor is restored to the pre-call `base` after
//!   the run. If `newsp` would fall below `stack_base + 1 MiB` the
//!   frame instead goes at the top and the cursor resets.
//! - The IMP frame's stack arguments are copied into the frame from
//!   `stackbytes`, clamped to 512 bytes (`min(stacksz, 512)`; a null
//!   pointer or `stacksz <= 0` copies nothing). Memory beyond the
//!   copied prefix is *not* zeroed: it holds whatever the reused
//!   stack region already contained.
//! - Only `x0`, `x1`, `v0`, `v1` (as resident `u64` pairs) survive the
//!   IMP call's whole-`Cpu` restore; everything else reverts to the
//!   saved state. Finally `pc` is set to `strip_pac(cpu.x[30])` taken
//!   from the *restored* (caller's) LR — not the guest's — and the
//!   function returns 1 whenever it ran, regardless of `run_interp`'s
//!   code (which is only traced, under `TL_TRACE_DL`, when non-zero).
//! - Register setup order matters: the CPU is zeroed, `gp[0..8]` (or
//!   zeros) is loaded, then `x0` is overwritten with `recv`, FP regs
//!   are loaded from `fp` if non-null, `x8` is overwritten last, and
//!   `pc`/`x30`/`sp` are set. A null `fp` leaves all `v` registers zero.
//! - `guest_call_imp` captures `gp`/`fp` from the current CPU, forces
//!   `gp[0] = recv`, copies 512 bytes from the current `sp`
//!   *unconditionally* (even when `imp == 0` will make the callee fail),
//!   and passes the current `x8` through as the callee's `x8` argument.
//! - Failure shapes differ by stack, preserved verbatim: the IMP stack
//!   `mmap` failure clears `g_imp_stack` to NULL and returns 0 (next
//!   call retries), but `ensure_handler_stack` stores even a
//!   `MAP_FAILED` result, and its `if (g_handler_stack) return 1;` then
//!   reports success on every later call. `imp == 0` returns 0 before
//!   any allocation or CPU touch in `guest_call_imp_regs`.
//! - All cursor/`sp` arithmetic wraps as C `uint64_t` arithmetic does;
//!   the alignment is `& ~15` (16-byte).
//!
//! Integration TODOs:
//! - Merge the locally defined `Cpu`, `CPU`, `GuestCallState` and the
//!   extern block with the shared definitions of slices 01/54/56
//!   (slice 01's `run_interp(&mut Cpu, decode_step)` and slice 54's
//!   `strip_pac`). This file is intentionally self-contained until then.
//! - Interpreter seam: C's `run_interp()` takes no arguments and reads
//!   the C TLS `cpu`. The core functions here therefore take the CPU
//!   explicitly plus a `RunInterp` closure (the slice-01 precedent), and
//!   the `*_current` wrappers supply the C `run_interp()` through that
//!   seam. At integration, replace the seam with slice 01's
//!   `run_interp(cpu, decode_step)` and unify CPU storage so the Rust
//!   mirror and the C `_Thread_local cpu` are one object; until then
//!   the `_current` wrappers are faithful only if both refer to the
//!   same storage. Note the wrappers hold the `CPU` RefCell borrow
//!   across the interpreter call, so they are not re-entrant entry
//!   points: nested guest calls from inside the interpreter must use
//!   the core form with the threaded `&mut Cpu` (which is re-entrant
//!   by construction, matching C's cursor design).
//! - `add_region` (slice 56) and `strip_pac_impl` (slice 54) stay
//!   C-owned through the extern decls below; rewire to the Rust slices
//!   when the registry/PAC storage moves.
//! - The trace line mirrors C's `fprintf(stderr, ...)` with
//!   `eprintln!`; the `TL_TRACE_DL` presence check still goes through
//!   libc `getenv` (non-null, even empty, counts as set) and is only
//!   evaluated when `rc != 0`, as C's `&&` short-circuit does.
//! - Not ported (out of slice scope): `run_guest_handler`, atexit
//!   push/drain, and the qsort comparator thunk — they are one-line
//!   callers of `run_guest_fn2` once it is wired.
//! - `ensure_handler_stack`'s sticky-`MAP_FAILED` quirk (above) is a
//!   latent C bug kept for faithfulness; fixing it (clear the slot on
//!   failure, like the IMP stack) is a separate, deliberate change.

use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, c_void};
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (values preserved from the C)
// ---------------------------------------------------------------------------

/// Handler and IMP stacks are both 8 MiB: `8*1024*1024`
/// (`hostcall.c:1401,1403,1468-1470,1473`).
pub const HANDLER_STACK_SIZE: usize = 8 * 1024 * 1024;
pub const IMP_STACK_SIZE: usize = 8 * 1024 * 1024;
/// Stack-argument window at every guest-call frame: the frame sits
/// 512 bytes below the cursor and at most 512 bytes are copied in
/// (`(base-512)`, `min(stacksz,512)`; `hostcall.c:476-481,506-508`).
pub const STACK_ARG_COPY_MAX: usize = 512;
/// Per-call cursor reserve below the IMP frame: `128*1024`
/// (`tl_guestcall_sp_cursor = newsp - 128*1024`, `hostcall.c:478`).
pub const IMP_STACK_RESERVE: u64 = 128 * 1024;
/// Low-water mark: a frame with `newsp < stack_base + 1024*1024` wraps
/// to the top of the IMP stack (`hostcall.c:477`).
pub const IMP_STACK_LOW_WATER: u64 = 1024 * 1024;
/// Stack alignment mask (`& ~15ULL` throughout).
pub const STACK_ALIGN_MASK: u64 = !15;

/// `PROT_READ`/`PROT_WRITE`/`MAP_PRIVATE`/`MAP_ANON` from `<sys/mman.h>`
/// on the macOS host (Linux `MAP_ANON` differs; see slice 37).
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
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]`, `sp`, `pc`, flags `N,Z,C,V`
/// (`V` renamed `v_flag`, as in slice 01), `v[32][2]`. A fresh value is
/// all-zero, matching both C's zero-initialised thread-local and the
/// `memset(&cpu, 0, sizeof(cpu))` each entry point performs.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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

/// 784 bytes on the 64-bit target: 248 + 8 + 8 + 4 flags + 4 pad + 512.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Cpu>() == 784);

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// libc `mmap` — allocates both guest stacks (never freed, as in C).
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    /// `memory.c:31` — register a guest region (slice 56 owns this).
    fn add_region(lo: u64, hi: u64);
    /// `interp.c:69` — run the guest interpreter on the C TLS `cpu`
    /// (slice 01 owns the Rust form; see TODOs). Only the `*_current`
    /// wrappers call this, through the `RunInterp` seam.
    fn run_interp() -> c_int;
    /// `memory.c:181` — PAC stripping (slice 54 owns the Rust form).
    fn strip_pac_impl(a: u64) -> u64;
    /// libc `getenv` — presence check for `TL_TRACE_DL` (null = unset,
    /// non-null even when empty = set, as in C).
    fn getenv(name: *const c_char) -> *mut c_char;
}

/// Port of the `tl.h:58` inline: `strip_pac` forwards to `strip_pac_impl`.
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    // SAFETY: plain integer argument; the C predicate's only effect is
    // reading the guest region registry (slice 54).
    unsafe { strip_pac_impl(a) }
}

/// The interpreter seam: runs the guest on `cpu` until `pc == 0` (or an
/// error exit) and returns the C `run_interp` code. `run_guest_fn2`
/// ignores the code; `guest_call_imp_regs` traces and discards it.
pub type RunInterp<'a> = &'a mut dyn FnMut(&mut Cpu) -> c_int;

// ---------------------------------------------------------------------------
// Per-thread guest-call stacks (hostcall.c:463-464, 1394)
// ---------------------------------------------------------------------------

/// Mirrors the three C thread-locals: `g_handler_stack`
/// (`hostcall.c:1394`), `g_imp_stack` and `tl_guestcall_sp_cursor`
/// (`hostcall.c:463-464`). Fields are `Cell`s so the cursor update made
/// before `run_interp` is visible to nested calls on the same thread,
/// exactly as the C TLS variables are. A `GuestCallState` is one
/// thread's stacks; the thread-local instance below is the C mirror.
#[derive(Debug)]
pub struct GuestCallState {
    /// `g_handler_stack`: base of the shared handler stack, or null
    /// (or `MAP_FAILED` after a failed first `mmap` — see the quirk in
    /// [`ensure_handler_stack`]).
    pub handler_base: Cell<*mut u8>,
    /// `g_imp_stack`: base of the IMP-call stack.
    pub imp_base: Cell<*mut u8>,
    /// `tl_guestcall_sp_cursor`: next IMP frame base minus the reserve.
    pub imp_cursor: Cell<u64>,
}

impl GuestCallState {
    pub const fn new() -> Self {
        Self {
            handler_base: Cell::new(ptr::null_mut()),
            imp_base: Cell::new(ptr::null_mut()),
            imp_cursor: Cell::new(0),
        }
    }
}

impl Default for GuestCallState {
    fn default() -> Self {
        Self::new()
    }
}

thread_local! {
    /// Mirrors `_Thread_local Cpu cpu` (`interp.c:4`); used only by the
    /// `*_current` wrappers (see TODOs).
    pub static CPU: RefCell<Cpu> = RefCell::new(Cpu::new());
    /// This thread's [`GuestCallState`] (the C `_Thread_local`s above).
    pub static GUEST_CALL_STATE: GuestCallState = GuestCallState::new();
}

// ---------------------------------------------------------------------------
// Small helpers mirroring individual C fragments
// ---------------------------------------------------------------------------

/// 16-byte stack alignment: `(v) & ~15ULL`.
#[inline]
pub const fn align16_down(v: u64) -> u64 {
    v & STACK_ALIGN_MASK
}

/// Aligned stack top: `((base + size) & ~15ULL)`, wrapping as C
/// `uint64_t` pointer arithmetic does (`hostcall.c:1410,1473`).
pub fn stack_top(base: u64, size: usize) -> u64 {
    align16_down(base.wrapping_add(size as u64))
}

/// Pack a resident `v[i]` pair into the `unsigned __int128` FP form:
/// `cpu.v[i][0] | ((unsigned __int128)cpu.v[i][1] << 64)`.
#[inline]
pub const fn join_v128(lo: u64, hi: u64) -> u128 {
    lo as u128 | ((hi as u128) << 64)
}

/// Split an `fp[i]` back into the resident pair:
/// `cpu.v[i][0] = (uint64_t)fp[i]; cpu.v[i][1] = (uint64_t)(fp[i] >> 64)`.
#[inline]
pub const fn split_v128(v: u128) -> [u64; 2] {
    [v as u64, (v >> 64) as u64]
}

/// Stack-argument copy length: `stacksz < 512 ? stacksz : 512`
/// (`hostcall.c:480`). In the Rust signatures the slice length stands
/// in for C's `stacksz` (see [`guest_call_imp_regs`]).
pub const fn stack_arg_copy_len(len: usize) -> usize {
    if len < STACK_ARG_COPY_MAX {
        len
    } else {
        STACK_ARG_COPY_MAX
    }
}

/// The IMP frame arithmetic of `hostcall.c:473-478`, as a pure function
/// of the incoming cursor: returns `(base, newsp, next_cursor)` where
/// `base` is the cursor the caller restores afterwards, `newsp` is the
/// frame's `sp`, and `next_cursor = newsp - 128*1024` is stored before
/// the guest runs. A zero cursor initialises to `top`; a `newsp` below
/// `stack_lo + 1 MiB` wraps the frame to the top (C's intermediate
/// `cursor = top` store on that path is overwritten by the reserve
/// subtraction before anything can observe it, so it is folded away).
pub fn imp_frame_layout(cursor: u64, top: u64, stack_lo: u64) -> (u64, u64, u64) {
    let cursor = if cursor == 0 { top } else { cursor };
    let base = cursor;
    let mut newsp = align16_down(base.wrapping_sub(STACK_ARG_COPY_MAX as u64));
    if newsp < stack_lo.wrapping_add(IMP_STACK_LOW_WATER) {
        newsp = align16_down(top.wrapping_sub(STACK_ARG_COPY_MAX as u64));
    }
    let next_cursor = newsp.wrapping_sub(IMP_STACK_RESERVE);
    (base, newsp, next_cursor)
}

/// `mmap(NULL, size, PROT_READ|PROT_WRITE, MAP_ANON|MAP_PRIVATE, -1, 0)`
/// as used for both stacks (`hostcall.c:1402,1468`). Never freed, as in C.
fn mmap_stack(size: usize) -> *mut c_void {
    // SAFETY: constant arguments, as in C; the result is a fresh
    // `size`-byte RW anonymous mapping, `MAP_FAILED`, or null-ish error
    // mapped through `MAP_FAILED` by libc.
    unsafe {
        mmap(
            ptr::null_mut(),
            size,
            PROT_READ | PROT_WRITE,
            MAP_ANON | MAP_PRIVATE,
            -1,
            0,
        )
    }
}

/// `getenv("TL_TRACE_DL")` presence (`hostcall.c:498`). Only called
/// when the earlier `rc != 0` term already passed, as in C.
fn trace_dl_env_set() -> bool {
    // SAFETY: string literal is NUL-terminated; the result is only
    // null-checked, never dereferenced, as in C.
    unsafe { !getenv(b"TL_TRACE_DL\0".as_ptr().cast::<c_char>()).is_null() }
}

// ---------------------------------------------------------------------------
// Handler stack + run_guest_fn2 (hostcall.c:1399-1416)
// ---------------------------------------------------------------------------

/// Port of `ensure_handler_stack` (`hostcall.c:1399-1405`): lazily
/// `mmap`s the 8 MiB handler stack and registers it with `add_region`.
/// Returns true iff the slot is (now) non-`MAP_FAILED`.
///
/// Preserved quirk: the slot stores even a `MAP_FAILED` result, and the
/// `if (g_handler_stack)` guard then treats `-1` as success on every
/// later call — unlike the IMP stack below, which clears its slot on
/// failure and retries. Kept verbatim; see TODOs.
pub fn ensure_handler_stack(state: &GuestCallState) -> bool {
    if !state.handler_base.get().is_null() {
        return true;
    }
    let p = mmap_stack(HANDLER_STACK_SIZE);
    state.handler_base.set(p as *mut u8);
    if p != MAP_FAILED {
        // SAFETY: `p` is the fresh mapping, live for the process; the
        // end is `p + HANDLER_STACK_SIZE` as in C (not the aligned top).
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
}

/// Port of `run_guest_fn2` (`hostcall.c:1406-1416`): run one guest
/// function on the shared handler stack and return its `x0`.
///
/// The whole `Cpu` is saved, zeroed, and restored (result `x0` is read
/// before the restore); `(void)run_interp()` discards the interpreter
/// code. `sp` is always the aligned top of the handler stack — there
/// is no cursor and no reserve, so nested calls share the frame area.
/// `x30 = 0` is the return sentinel that stops the interpreter.
pub fn run_guest_fn2(
    cpu: &mut Cpu,
    state: &GuestCallState,
    guest_fn: u64,
    a0: u64,
    a1: u64,
    run: RunInterp<'_>,
) -> i64 {
    if !ensure_handler_stack(state) {
        return 0;
    }
    let saved = *cpu;
    *cpu = Cpu::new();
    cpu.sp = stack_top(
        state.handler_base.get() as usize as u64,
        HANDLER_STACK_SIZE,
    );
    cpu.pc = guest_fn;
    cpu.x[0] = a0;
    cpu.x[1] = a1;
    cpu.x[30] = 0;
    let _ = run(cpu);
    let r = cpu.x[0] as i64;
    *cpu = saved;
    r
}

// ---------------------------------------------------------------------------
// IMP stack + guest_call_imp_regs / guest_call_imp (hostcall.c:465-509)
// ---------------------------------------------------------------------------

/// The lazy `g_imp_stack` allocation inside `guest_call_imp_regs`
/// (`hostcall.c:467-471`): on `mmap` failure the slot is cleared to
/// NULL and false is returned (the next call retries) — the opposite
/// of the handler stack's sticky failure. On success the 8 MiB region
/// is registered with `add_region`.
fn ensure_imp_stack(state: &GuestCallState) -> bool {
    if !state.imp_base.get().is_null() {
        return true;
    }
    let p = mmap_stack(IMP_STACK_SIZE);
    if p == MAP_FAILED {
        state.imp_base.set(ptr::null_mut());
        return false;
    }
    state.imp_base.set(p as *mut u8);
    // SAFETY: `p` is the fresh mapping, live for the process.
    unsafe {
        add_region(
            p as usize as u64,
            (p as usize as u64).wrapping_add(IMP_STACK_SIZE as u64),
        )
    };
    true
}

/// Register setup of `guest_call_imp_regs` (`hostcall.c:483-488`):
/// zero the CPU, load `gp[0..8]` (zeros for a null `gp`), overwrite
/// `x0` with `recv`, load `fp` into `v[0..8]` if non-null, overwrite
/// `x8`, then set `pc = imp`, `x30 = 0` (return sentinel) and
/// `sp = newsp`.
pub fn setup_imp_cpu(
    cpu: &mut Cpu,
    imp: u64,
    recv: u64,
    gp: Option<&[u64; 8]>,
    fp: Option<&[u128; 8]>,
    x8: u64,
    newsp: u64,
) {
    *cpu = Cpu::new();
    for i in 0..8 {
        cpu.x[i] = gp.map_or(0, |g| g[i]);
    }
    cpu.x[0] = recv;
    if let Some(fp) = fp {
        for i in 0..8 {
            cpu.v[i] = split_v128(fp[i]);
        }
    }
    cpu.x[8] = x8;
    cpu.pc = imp;
    cpu.x[30] = 0;
    cpu.sp = newsp;
}

/// Teardown of `guest_call_imp_regs` (`hostcall.c:490-497` minus the
/// cursor/`pc` lines, which the caller handles in C order): restore
/// the saved CPU wholesale, then re-apply only the guest's
/// `x0`, `x1`, `v0` and `v1`.
pub fn restore_imp_cpu(cpu: &mut Cpu, saved: &Cpu, ox0: u64, ox1: u64, ov0: u128, ov1: u128) {
    *cpu = *saved;
    cpu.x[0] = ox0;
    cpu.x[1] = ox1;
    cpu.v[0] = split_v128(ov0);
    cpu.v[1] = split_v128(ov1);
}

/// Argument capture of `guest_call_imp` (`hostcall.c:503-507`):
/// `gp`/`fp` snapshot the current `x[0..8]`/`v[0..8]`, `gp[0]` is
/// forced to `recv`, and 512 bytes are copied from the current `sp`.
///
/// # Safety
/// C-faithful precondition: the 512-byte copy from `cpu.sp` is
/// unconditional, so `cpu.sp` must point at 512 readable bytes even
/// if the eventual `imp` is 0.
pub unsafe fn capture_imp_args(cpu: &Cpu, recv: u64) -> ([u64; 8], [u128; 8], [u8; 512]) {
    let mut gp = [0u64; 8];
    let mut fp = [0u128; 8];
    for i in 0..8 {
        gp[i] = cpu.x[i];
        fp[i] = join_v128(cpu.v[i][0], cpu.v[i][1]);
    }
    gp[0] = recv;
    let mut stackbytes = [0u8; 512];
    // SAFETY: mirrors C's `memcpy(stackbytes, (void *)cpu.sp, 512)`;
    // see the precondition above. The destination is a fresh local.
    unsafe {
        ptr::copy_nonoverlapping(cpu.sp as *const u8, stackbytes.as_mut_ptr(), 512);
    }
    (gp, fp, stackbytes)
}

/// Port of `guest_call_imp_regs` (`hostcall.c:465-501`): run the guest
/// IMP at `imp` with receiver `recv` (returns 1 when it ran, 0 when
/// there is no IMP or the IMP stack cannot be allocated).
///
/// C's `(stackbytes, stacksz)` pair collapses to `Option<&[u8]>` whose
/// length plays `stacksz`'s role: `None` is the null pointer (copy
/// nothing) and the copy is clamped to 512 bytes (`stacksz <= 0`
/// copies nothing, as does an empty slice). `gp`/`fp` are `Option`s
/// mirroring the nullable C pointers.
///
/// Order preserved: allocate, save CPU, frame the cursor (stored
/// before the run so nested calls go below this frame), copy stack
/// args, set up registers, run, capture `x0`/`x1`/`v0`/`v1`, restore
/// the CPU and the cursor (`base`), re-apply the captured outputs,
/// trace a non-zero `rc` under `TL_TRACE_DL`, and finally set
/// `pc = strip_pac(restored x30)`.
pub fn guest_call_imp_regs(
    cpu: &mut Cpu,
    state: &GuestCallState,
    imp: u64,
    recv: u64,
    gp: Option<&[u64; 8]>,
    fp: Option<&[u128; 8]>,
    stackbytes: Option<&[u8]>,
    x8: u64,
    run: RunInterp<'_>,
) -> c_int {
    if imp == 0 {
        return 0;
    }
    if !ensure_imp_stack(state) {
        return 0;
    }
    let saved = *cpu;
    let stack_lo = state.imp_base.get() as usize as u64;
    let top = stack_top(stack_lo, IMP_STACK_SIZE);
    let (base, newsp, next_cursor) =
        imp_frame_layout(state.imp_cursor.get(), top, stack_lo);
    state.imp_cursor.set(next_cursor);
    if let Some(bytes) = stackbytes {
        let cp = stack_arg_copy_len(bytes.len());
        if cp > 0 {
            // SAFETY: `newsp` lies inside the ensured IMP stack (the
            // frame is at least the 512-byte window below `base`, or
            // at the aligned top after a low-water reset) and `cp`
            // never exceeds that window; `bytes` is a valid slice.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), newsp as *mut u8, cp);
            }
        }
    }
    setup_imp_cpu(cpu, imp, recv, gp, fp, x8, newsp);
    let rc = run(cpu);
    let ox0 = cpu.x[0];
    let ox1 = cpu.x[1];
    let ov0 = join_v128(cpu.v[0][0], cpu.v[0][1]);
    let ov1 = join_v128(cpu.v[1][0], cpu.v[1][1]);
    restore_imp_cpu(cpu, &saved, ox0, ox1, ov0, ov1);
    state.imp_cursor.set(base);
    if rc != 0 && trace_dl_env_set() {
        eprintln!("tl-run: guest IMP {:#x} rc={}", imp, rc);
    }
    cpu.pc = strip_pac(cpu.x[30]);
    1
}

/// Port of `guest_call_imp` (`hostcall.c:502-509`): capture the current
/// registers and 512 stack bytes (see [`capture_imp_args`]), then call
/// the IMP through [`guest_call_imp_regs`] with the current `x8`.
///
/// The `x8` value is read before the callee zeroes the CPU, matching
/// C's argument evaluation at the call.
pub fn guest_call_imp(
    cpu: &mut Cpu,
    state: &GuestCallState,
    imp: u64,
    recv: u64,
    run: RunInterp<'_>,
) -> c_int {
    // SAFETY: `cpu` is the live guest CPU; its `sp` is the guest stack
    // pointer C copies from unconditionally (`hostcall.c:507`), so 512
    // bytes are readable there under the same contract C relies on.
    let (gp, fp, stackbytes) = unsafe { capture_imp_args(cpu, recv) };
    let x8 = cpu.x[8];
    guest_call_imp_regs(
        cpu,
        state,
        imp,
        recv,
        Some(&gp),
        Some(&fp),
        Some(&stackbytes),
        x8,
        run,
    )
}

// ---------------------------------------------------------------------------
// *_current wrappers against the thread-local mirrors (see TODOs)
// ---------------------------------------------------------------------------

/// [`run_guest_fn2`] against this thread's `CPU`/`GUEST_CALL_STATE`,
/// supplying C's `run_interp()` through the seam. Non-re-entrant entry
/// shim: the `CPU` borrow is held across the interpreter call (only
/// safe until CPU storage is unified — see TODOs).
pub fn run_guest_fn2_current(guest_fn: u64, a0: u64, a1: u64) -> i64 {
    // Integration: operate on the canonical glue CPU directly (the
    // guest run re-enters the interpreter on the same storage).
    let cpu = unsafe { &mut *crate::glue::cpu_ptr().cast::<Cpu>() };
    GUEST_CALL_STATE.with(|state| {
        let mut run = |_: &mut Cpu| -> c_int {
            // SAFETY: glue `run_interp` runs on the canonical CPU.
            unsafe { run_interp() }
        };
        run_guest_fn2(cpu, state, guest_fn, a0, a1, &mut run)
    })
}

/// [`guest_call_imp_regs`] against the thread-local mirrors; see
/// [`run_guest_fn2_current`] for the seam and re-entrancy caveat.
pub fn guest_call_imp_regs_current(
    imp: u64,
    recv: u64,
    gp: Option<&[u64; 8]>,
    fp: Option<&[u128; 8]>,
    stackbytes: Option<&[u8]>,
    x8: u64,
) -> c_int {
    let cpu = unsafe { &mut *crate::glue::cpu_ptr().cast::<Cpu>() };
    GUEST_CALL_STATE.with(|state| {
        let mut run = |_: &mut Cpu| -> c_int {
            // SAFETY: as in `run_guest_fn2_current`.
            unsafe { run_interp() }
        };
        guest_call_imp_regs(
            cpu,
                state,
                imp,
                recv,
                gp,
                fp,
                stackbytes,
                x8,
                &mut run,
            )
    })
}

/// [`guest_call_imp`] against the thread-local mirrors; see
/// [`run_guest_fn2_current`] for the seam and re-entrancy caveat.
pub fn guest_call_imp_current(imp: u64, recv: u64) -> c_int {
    let cpu = unsafe { &mut *crate::glue::cpu_ptr().cast::<Cpu>() };
    GUEST_CALL_STATE.with(|state| {
        let mut run = |_: &mut Cpu| -> c_int {
            // SAFETY: as in `run_guest_fn2_current`.
            unsafe { run_interp() }
        };
        guest_call_imp(cpu, state, imp, recv, &mut run)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_top_aligns_down_to_16() {
        assert_eq!(stack_top(0x1000, 8 * 1024 * 1024), 0x1000 + 8 * 1024 * 1024);
        // Unaligned base: the sum is aligned *down*, as C's `& ~15ULL`.
        assert_eq!(stack_top(0x1003, 0x1000), 0x2000);
        assert_eq!(align16_down(0xFFFF), 0xFFF0);
    }

    #[test]
    fn imp_frame_initializes_zero_cursor_to_top() {
        let lo = 0x1_0000_0000u64;
        let top = lo + 8 * 1024 * 1024;
        let (base, newsp, next) = imp_frame_layout(0, top, lo);
        assert_eq!(base, top);
        assert_eq!(newsp, top - 512);
        assert_eq!(next, newsp - 128 * 1024);
    }

    #[test]
    fn imp_frame_reserves_128kib_and_restores_base() {
        let lo = 0x1_0000_0000u64;
        let top = lo + 8 * 1024 * 1024;
        let cursor = lo + 4 * 1024 * 1024;
        let (base, newsp, next) = imp_frame_layout(cursor, top, lo);
        assert_eq!(base, cursor);
        assert_eq!(newsp, cursor - 512);
        assert_eq!(next, cursor - 512 - 128 * 1024);
        // Boundary: newsp exactly at the low-water mark does not reset
        // (C's test is strict `<`).
        let edge = lo + 1024 * 1024 + 512;
        let (base2, newsp2, _) = imp_frame_layout(edge, top, lo);
        assert_eq!(base2, edge);
        assert_eq!(newsp2, lo + 1024 * 1024);
    }

    #[test]
    fn imp_frame_resets_to_top_below_low_water() {
        let lo = 0x1_0000_0000u64;
        let top = lo + 8 * 1024 * 1024;
        let low = lo + 1024 * 1024 + 256; // newsp would be lo+1MiB-256
        let (base, newsp, next) = imp_frame_layout(low, top, lo);
        assert_eq!(base, low, "restore target is the pre-call cursor");
        assert_eq!(newsp, top - 512);
        assert_eq!(next, top - 512 - 128 * 1024);
    }

    #[test]
    fn stack_arg_copy_len_clamps_at_512() {
        assert_eq!(stack_arg_copy_len(0), 0);
        assert_eq!(stack_arg_copy_len(100), 100);
        assert_eq!(stack_arg_copy_len(512), 512);
        assert_eq!(stack_arg_copy_len(4096), 512);
    }

    #[test]
    fn v128_join_split_roundtrip() {
        let v = join_v128(0x1122_3344_5566_7788, 0x99AA_BBCC_DDEE_FF00);
        assert_eq!(v as u64, 0x1122_3344_5566_7788);
        assert_eq!((v >> 64) as u64, 0x99AA_BBCC_DDEE_FF00);
        assert_eq!(
            split_v128(v),
            [0x1122_3344_5566_7788, 0x99AA_BBCC_DDEE_FF00]
        );
    }

    #[test]
    fn handler_stack_map_failed_result_is_sticky_success() {
        // Preserved C quirk: a failed first mmap leaves MAP_FAILED in
        // the slot, and `if (g_handler_stack) return 1;` then succeeds.
        let state = GuestCallState::new();
        state.handler_base.set(usize::MAX as *mut u8);
        assert!(ensure_handler_stack(&state));
    }

    #[test]
    fn run_guest_fn2_zeroes_restores_and_returns_x0_as_i64() {
        let state = GuestCallState::new();
        let mut buf = vec![0u8; 4096];
        state.handler_base.set(buf.as_mut_ptr());
        let base = buf.as_ptr() as usize as u64;

        let mut cpu = Cpu::new();
        cpu.x[5] = 0xAA;
        cpu.sp = 0x1230;
        cpu.pc = 0x9999;
        cpu.n = true;
        cpu.v[3] = [7, 8];
        let saved = cpu;

        let mut fake_run = |c: &mut Cpu| -> c_int {
            // Fresh zeroed CPU at the aligned handler-stack top.
            assert_eq!(c.pc, 0x5000);
            assert_eq!(c.x[0], 11);
            assert_eq!(c.x[1], 22);
            assert_eq!(c.x[30], 0, "LR sentinel");
            assert_eq!(c.x[5], 0);
            assert!(!c.n);
            assert_eq!(c.sp, align16_down(base.wrapping_add(8 * 1024 * 1024)));
            // Guest scribbles; its code must be ignored by the caller.
            c.x[0] = (-5i64) as u64;
            c.x[5] = 0xDEAD;
            c.pc = 0;
            126
        };
        let r = run_guest_fn2(&mut cpu, &state, 0x5000, 11, 22, &mut fake_run);
        assert_eq!(r, -5);
        assert_eq!(cpu, saved, "whole CPU restored, flags included");
    }

    #[test]
    fn setup_imp_cpu_loads_registers_recv_wins_x8_last() {
        let mut cpu = Cpu::new();
        cpu.x[9] = 0xFFFF;
        cpu.n = true;
        let gp = [100u64, 101, 102, 103, 104, 105, 106, 107];
        let fp = std::array::from_fn(|i| join_v128(i as u64, i as u64 + 1000));
        setup_imp_cpu(&mut cpu, 0x6000, 0xBEEF, Some(&gp), Some(&fp), 0x8888, 0x7000);
        assert_eq!(cpu.x[0], 0xBEEF, "recv overwrites gp[0]");
        assert_eq!(cpu.x[1], 101);
        assert_eq!(cpu.x[7], 107);
        assert_eq!(cpu.x[8], 0x8888);
        assert_eq!(cpu.x[9], 0, "zeroed before load");
        assert!(!cpu.n);
        for i in 0..8 {
            assert_eq!(cpu.v[i], [i as u64, i as u64 + 1000]);
        }
        assert_eq!(cpu.pc, 0x6000);
        assert_eq!(cpu.x[30], 0, "LR sentinel");
        assert_eq!(cpu.sp, 0x7000);
    }

    #[test]
    fn setup_imp_cpu_null_gp_fp_leave_zeros() {
        let mut cpu = Cpu::new();
        cpu.x[1] = 55;
        cpu.v[2] = [1, 2];
        setup_imp_cpu(&mut cpu, 0x6000, 42, None, None, 9, 0x7000);
        assert_eq!(cpu.x[0], 42);
        assert_eq!(cpu.x[1], 0);
        assert_eq!(cpu.x[8], 9);
        assert_eq!(cpu.v[2], [0, 0]);
    }

    #[test]
    fn restore_imp_cpu_keeps_only_x0_x1_v0_v1() {
        let mut saved = Cpu::new();
        saved.x[0] = 1;
        saved.x[5] = 0x5555;
        saved.sp = 0x1230;
        saved.pc = 0x9999;
        saved.x[30] = 0x7777;
        saved.v[0] = [10, 11];
        saved.v[2] = [20, 21];

        let mut cpu = Cpu::new();
        cpu.x[0] = 0x1111;
        cpu.x[1] = 0x2222;
        cpu.x[5] = 0xDEAD;
        cpu.v[0] = [0xA0, 0xA1];
        cpu.v[1] = [0xB0, 0xB1];
        cpu.v[2] = [0xC0, 0xC1];
        cpu.pc = 0xBEEF;
        let (ox0, ox1) = (cpu.x[0], cpu.x[1]);
        let ov0 = join_v128(cpu.v[0][0], cpu.v[0][1]);
        let ov1 = join_v128(cpu.v[1][0], cpu.v[1][1]);
        restore_imp_cpu(&mut cpu, &saved, ox0, ox1, ov0, ov1);
        assert_eq!(cpu.x[0], 0x1111);
        assert_eq!(cpu.x[1], 0x2222);
        assert_eq!(cpu.v[0], [0xA0, 0xA1]);
        assert_eq!(cpu.v[1], [0xB0, 0xB1]);
        // Everything else reverts to the saved caller state; pc is set
        // by the caller from the restored x30 (0x7777), as in C.
        assert_eq!(cpu.x[5], 0x5555);
        assert_eq!(cpu.v[2], [20, 21]);
        assert_eq!(cpu.sp, 0x1230);
        assert_eq!(cpu.pc, 0x9999);
        assert_eq!(cpu.x[30], 0x7777);
    }

    #[test]
    fn capture_imp_args_snapshots_registers_and_stack() {
        let mut backing = vec![0u8; 1024];
        for (i, b) in backing.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let mut cpu = Cpu::new();
        for i in 0..8 {
            cpu.x[i] = 200 + i as u64;
            cpu.v[i] = [300 + i as u64, 400 + i as u64];
        }
        cpu.sp = backing.as_ptr() as usize as u64;
        // SAFETY: `cpu.sp` points at the 1024-byte `backing` buffer.
        let (gp, fp, stackbytes) = unsafe { capture_imp_args(&cpu, 0xCAFE) };
        assert_eq!(gp[0], 0xCAFE, "recv forced into gp[0]");
        assert_eq!(gp[1], 201);
        assert_eq!(gp[7], 207);
        assert_eq!(fp[0], join_v128(300, 400));
        assert_eq!(fp[7], join_v128(307, 407));
        assert_eq!(&stackbytes[..], &backing[..512]);
    }
}
