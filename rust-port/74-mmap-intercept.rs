//! Slice 74 — guest `mmap` / `mprotect` / `munmap` intercepts in
//! `host_call_dispatch`, plus the adjacent `pthread_jit_write_protect_np`
//! stub that sits in the same dispatch cluster.
//!
//! C sources ported:
//! - `src/hostcall.c:1792-1813` — `mmap`: strip `PROT_EXEC` (`&~4`) and
//!   `MAP_JIT` (`&~0x800`) for the host call; `MAP_FIXED` single-region
//!   containment check under `g_regions_lock` with synthetic
//!   `errno = EINVAL`, `x0 = -1` on partial overlap; host call via
//!   `tl_host_call(fn, x0, len, prot, flags, x4, x5, NULL, 0)`; on
//!   `r != -1 && r > 0`, `add_region(r, r + len)` (len *unrounded*);
//!   `x0 = (uint64_t)r`, `pc = strip_pac(x30)`.
//! - `src/hostcall.c:1814-1817` — `mprotect`: unconditional stub,
//!   `x0 = 0`, `pc = strip_pac(x30)`. No argument is read, nothing is
//!   validated or recorded, no host call is made ("registry-only: host
//!   pages stay RW" per the C comment — though today there is no prot
//!   column for the registry to record anything *in*).
//! - `src/hostcall.c:1818-1822` — `munmap`: host call first via
//!   `tl_host_call(fn, x0, x1, 0, 0, 0, 0, NULL, 0)`; only on `r == 0`,
//!   `remove_region_range(x0, x0 + x1)`; `x0 = (uint64_t)r`.
//! - `src/hostcall.c:1823-1825` — `pthread_jit_write_protect_np`:
//!   `x0 = 1`, `pc = strip_pac(x30)` (any argument ignored).
//! - `src/hostcall.c:1635-2194` — `host_call_dispatch` context: exact
//!   `strcmp` name match (no leading-underscore spellings reach these
//!   rows; `resolve_symbol` strips one `_` before storing import names,
//!   `hostcall.c:73`), and the generic tail at `:2174-2193` that every
//!   *unintercepted* name falls into (6 GP args + 8 guest-stack slots
//!   via `tl_host_call`, result to `x0`, no registry update).
//! - `src/tl.h:28-29` — `tl_host_call` prototype (`long` = LP64 `i64`);
//!   `:34` `align_up` is *not* used by these handlers today;
//!   `:45-53` `MAX_REGIONS 65536`, `Region { lo, hi }`,
//!   `g_regions`/`g_nregions`/`g_regions_lock`, `add_region` /
//!   `remove_region_range` declarations; `:56-58` `strip_pac` inline
//!   forwarding to `strip_pac_impl`; `:61-62` `Cpu` layout.
//! - `src/memory.c:31-83` (`add_region`: sorted merge, loud `exit(126)`
//!   at cap *after* the host call has already succeeded),
//!   `:85-123` (`remove_region_range`: split/survivor/tombstone) and
//!   `:125-145` (`in_regions`, lock-free) — referenced via externs
//!   only; the registry itself is slice 56 (`56-memory-regions-cap.rs`).
//! - `src/interp.c:45-54` — `svc_emulate`, referenced only: it has no
//!   `SYS_mmap` (197) / `SYS_munmap` (73) / `SYS_mprotect` (74) cases,
//!   so raw-svc guests still get `return -1` -> interpreter `126`.
//!
//! Absent in C today (verified by grep over `src/`): there is **no**
//! `mach_vm_allocate` / `mach_vm_map` / `mach_vm_remap` /
//! `mach_vm_deallocate` / `vm_protect` intercept anywhere. Those names
//! fall through to the generic tail above: `mach_vm_allocate` (4 args)
//! happens to be forwarded with its out-pointer intact but is never
//! registered; `mach_vm_map` (11 args) is squeezed through the
//! 6-GP + 8-stack-slot trampoline shape and never registered. This
//! slice deliberately invents no Mach handler — see TODOs.
//!
//! Internal (non-guest) `add_region` call sites in `hostcall.c`, read
//! for context but *not* part of this slice — they call host `mmap`
//! directly (not `tl_host_call`) and pair it with registration:
//! `:468-470` (`guest_call_imp_regs` 8 MiB IMP stack), `:1402-1403`
//! (`ensure_handler_stack`), `:1458-1460` (`tl_tlv_bootstrap_impl`
//! block; `calloc` fallback is *not* registered), `:2198-2201`
//! (guest thread stack; teardown at `:2214` host-`munmap`s *without*
//! deregistering). Also `src/main.c:132-135` (main guest stack) and
//! `src/loader.c:273` (loader segments). Only the guest `mmap` /
//! `munmap` rows (`:1811`, `:1820`) are ported here.
//!
//! Behaviour preserved verbatim (do not "fix" while integrating):
//! - Host prot is guest prot with *only* bit 2 (`PROT_EXEC`) cleared —
//!   `RWX -> RW`, `RX -> R`, `X-only -> PROT_NONE`, unknown bits pass
//!   through. It is *not* the v2 two-state `NONE | RW` superset.
//! - Host flags are guest flags with *only* `MAP_JIT` (`0x800`) cleared;
//!   `MAP_FIXED` (`0x10`), `MAP_ANON`, `MAP_SHARED`, `MAP_NORESERVE`
//!   and the `fd`/`off` slots (including V8's `VM_MAKE_TAG(255)`
//!   pseudo-fd on anon mappings) pass through untouched.
//! - `MAP_FIXED` check scans regions in order and stops at the *first*
//!   overlap (tombstones included, exactly as C iterates
//!   `g_regions[..g_nregions]`); contained-in-that-one-region passes
//!   whatever its kind (segment/stack included), disjoint passes,
//!   partial overlap of the first overlapping region is
//!   `-1`/`EINVAL` with no host call and no registry change.
//!   `a + len` is wrapping `u64` arithmetic, as in C — an overflowing
//!   range can thereby *pass* the check; see TODO.
//! - No `len == 0`, alignment, overflow, or prot-bit validation on any
//!   of the three handlers; `len` is registered unrounded.
//! - Registration happens iff `r != -1 && r > 0` (signed `long`
//!   comparison): a (hypothetical) `0` return is *not* registered.
//! - `mprotect` always returns 0 — zero len, unaligned, unregistered,
//!   `PROT_NONE` reservations, everything. `errno` is untouched.
//! - `munmap` deregisters iff the host returned exactly 0, and only
//!   *after* the host unmap (registry-lags-host window preserved).
//! - Error convention (import path): `x0 = (uint64_t)r` verbatim
//!   (`-1` included), `pc = strip_pac(x30)` on every path. The only
//!   synthetic errno write in this cluster is the `MAP_FIXED` reject
//!   (`errno = EINVAL` = host `*__error()`, slice 75); host-call
//!   failures otherwise propagate whatever host errno the callee left.
//!   There is no guest TLS errno cell anywhere in C today.
//!
//! Known gaps — TODOs (specs `agents-next/02-mmap-registry-v2.md` and
//! `agents-next/43-wx-mprotect.md`; flagging only, *not* implemented):
//! - TODO(02 §3 / 43 §3): registry v2 — `guest_prot`/`kind`/`host_prot`
//!   columns, split/coalesce-on-equality only, tombstone-free removal
//!   with compaction, locked queries (`in_regions` is lock-free in C;
//!   only the `MAP_FIXED` scan above takes `g_regions_lock`), and a
//!   `g_region_gen` bump per mutation (43 §3). Until then `mprotect`
//!   has nowhere to record anything and fetch/load/store check
//!   presence only, never prot.
//! - TODO(02 §4 / 43 §4): `mmap` validation — `len == 0` ->
//!   `-1`/`EINVAL`, page rounding of the registered length,
//!   `addr + len` overflow check, prot bits outside `R|W|X` ->
//!   `EINVAL`, cap preflight *before* the host call (today `add_region`
//!   `exit(126)`s after a successful host mapping). Specs disagree on
//!   policy details the integrator must resolve: 02 I5 keeps loud
//!   `exit(126)` preflighted, 43 §3 wants guest-visible `-1`/`ENOMEM`
//!   with the fatal only as backstop; 02 §4 step 3 honours `MAP_FIXED`
//!   only inside `MAP`/`JIT` reservations, 43 §4 step 4 also honours
//!   disjoint ranges (identity-VA residue risk noted there).
//! - TODO(02 §4 step 4 / 43 §2,§4): two-state host prot — guest
//!   `NONE` -> host `PROT_NONE`, anything else -> host `RW` (never
//!   `PROT_EXEC`), except `MAP_SHARED` keeps its exact stripped prot
//!   (02). Today an `RX` guest page is host-`R` and an `X`-only page
//!   host-`NONE`, so the first patch store host-faults (exit 139).
//! - TODO(02 §5 / 43 §5): real `mprotect` — validation (aligned,
//!   overflow, prot bits), atomic full-coverage preflight
//!   (`ENOMEM` on partial coverage, `REG_GUARD` excluded, segments
//!   allowed), split/set/coalesce of `guest_prot` only, cap
//!   preflight, materialisation of never-committed `HOST_NONE` slices
//!   on flip-up. The specs *disagree* on materialisation: 02 §5
//!   rule 3 fresh-anon `MAP_FIXED` remap, 43 §5.5 host
//!   `mprotect(slice, RW)` preserving contents across a
//!   `NONE -> RW` round trip. Pick one at integration; today neither
//!   happens (`PROT_NONE` reservation slices fault on first touch).
//! - TODO(02 §6.1 / 43 §6): `munmap` order — validate
//!   (aligned, `len > 0`, no overflow, kinds subset of `{MAP, JIT}` ->
//!   `-1`/`EINVAL`), deregister *first*, then host unmap, re-insert a
//!   snapshot on host failure. Today a guest can host-unmap loader
//!   segments, stacks, or unregistered host pages and the registry
//!   only learns on success.
//! - TODO(02 §1,§7 / 43 §12): registration-site migration — loader
//!   segments are host-`mprotect`ed to real `initprot` (incl.
//!   `PROT_EXEC`) in `loader.c`, guest stacks register guard+usable as
//!   one region, thread teardown `munmap`s without deregistering
//!   (`hostcall.c:2214`). The `MAP_FIXED` containment hole (contained
//!   in a *segment* passes) is only closable once kinds exist.
//! - TODO(02 §6.2-6.3 / 43 §6,§7): adjacent intercepts missing in C —
//!   `madvise` (coverage guard, then forward; today generic forward),
//!   `pthread_jit_write_protect_supported_np` -> `1` (today generic
//!   forward -> host `0` on Intel), `pthread_jit_write_with_callback_np`
//!   -> run the callback interpreted via `run_guest_fn2` (today the
//!   host is handed a guest VA as a function pointer — worst case in
//!   43 §1), `sys_icache_invalidate` / `__builtin___clear_cache` ->
//!   no-op `0`. The existing toggle stub's `x0 = 1` is also dead
//!   (SDK prototype is `void`; 43 §7) — preserved here because faithful
//!   porting beats fixing, flagged for the WX pass.
//! - TODO(02 §6.4-6.5 / 43 §5.4 / 46): errno seam and raw `svc` —
//!   one `guest_fail()`-style helper (host errno + `x0 = -1` + guest
//!   `__error` cell sync, deferred to agents-next/46), and
//!   `SYS_mmap` 197 / `SYS_munmap` 73 / `SYS_mprotect` 74 /
//!   `SYS_madvise` 75 cases in `svc_emulate` sharing these cores with
//!   the Darwin `-errno` / `C = 1` return convention.
//! - TODO(43 §9 / 02 out-of-scope): `mach_vm_remap` emulation
//!   (`memcpy` + set destination prot `RX` when its stub lands — never
//!   forward) and the wider Mach doors (`mach_vm_allocate` /
//!   `mach_vm_map` registration) are separate specs; nothing here
//!   intercepts them.
//!
//! Integration TODOs:
//! - Merge the locally defined `Cpu`/`CPU`, `Region`, the registry
//!   externs and the mutex guard with slices 01/54/56; the errno
//!   helpers duplicate slice 75 (`75-errno-time.rs`) — keep one copy.
//!   `add_region` / `remove_region_range` / `strip_pac_impl` stay
//!   C-/54-56-owned until cutover; do not run two registries.
//! - Hook `try_handle_mmap_family` into `host_call_dispatch` at the C
//!   positions (`hostcall.c:1792-1825`), i.e. after the string/function
//!   pointer intercepts and before the FP-variadic/generic tail.
//!   `true` maps to C's `return` from dispatch.
//! - This slice snapshots the region table under `g_regions_lock` for
//!   the `MAP_FIXED` scan, then releases the lock before the host
//!   call — mirroring C's lock/scan/unlock window (and avoiding a
//!   deadlock: `add_region` re-takes the same non-recursive mutex).
//!   The copy is the only deviation: at integration, scan the locked
//!   Rust registry in place (slice 56) instead of copying.

use std::cell::RefCell;
use std::ffi::{c_int, c_void};
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (Darwin <sys/mman.h> / <sys/errno.h> spellings, as in C)
// ---------------------------------------------------------------------------

/// `PROT_NONE`. Guest and host share the bit values on Darwin.
pub const PROT_NONE: u64 = 0;
/// `PROT_READ`.
pub const PROT_READ: u64 = 1;
/// `PROT_WRITE`.
pub const PROT_WRITE: u64 = 2;
/// `PROT_EXEC` — the bit stripped for the host mapping (`&~4ULL`).
pub const PROT_EXEC: u64 = 4;
/// `MAP_FIXED` — the flag that arms the containment check (`0x10`).
pub const MAP_FIXED: u64 = 0x10;
/// `MAP_JIT` — the flag stripped for the host mapping (`&~0x800ULL`).
pub const MAP_JIT: u64 = 0x800;
/// `EINVAL` (Darwin numbering, arch-independent). Written to host errno
/// by the `MAP_FIXED` reject only.
pub const EINVAL: c_int = 22;
/// `ENOMEM` — named for the v2 TODOs; no path in current C sets it here.
pub const ENOMEM: c_int = 12;

/// `tl.h:45` `#define MAX_REGIONS 65536`.
pub const MAX_REGIONS: usize = 65_536;

// ---------------------------------------------------------------------------
// Region entry (tl.h:46) and C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// `tl.h:46` `typedef struct { uint64_t lo, hi; } Region;` — a half-open
/// guest interval `[lo, hi)`; presence-only (no prot/kind columns today,
/// see TODOs). A tombstone is the empty interval `lo == hi` left by
/// `remove_region_range` (slice 56).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub lo: u64,
    pub hi: u64,
}

/// Opaque `pthread_mutex_t` (storage stays C-owned; we take its address).
pub type PthreadMutex = c_void;

extern "C" {
    // Registry storage owned by memory.c:27-29 (slice 56 cutover TBD).
    pub static mut g_regions: [Region; MAX_REGIONS];
    pub static mut g_nregions: c_int;
    pub static mut g_regions_lock: PthreadMutex;

    // tl.h:28 — long tl_host_call(void*, long x6, uint64_t*, long).
    // Darwin LP64: C `long` is `i64`; guest `u64` args cross as bit
    // patterns via `as` casts in the wrappers below, as in C's implicit
    // uint64_t -> long conversion at the call sites.
    fn tl_host_call(
        host_fn: *mut c_void,
        a0: i64,
        a1: i64,
        a2: i64,
        a3: i64,
        a4: i64,
        a5: i64,
        stack_args: *mut u64,
        n_stack: i64,
    ) -> i64;
    /// `memory.c:31` — register `[lo, hi)` (sorted merge; `exit(126)` at cap).
    fn add_region(lo: u64, hi: u64);
    /// `memory.c:85` — deregister `[lo, hi)` (split/survivor/tombstone).
    fn remove_region_range(lo: u64, hi: u64);
    /// `memory.c:181` via `tl.h:58` — conditional PAC strip.
    fn strip_pac_impl(a: u64) -> u64;

    fn pthread_mutex_lock(mutex: *mut c_void) -> c_int;
    fn pthread_mutex_unlock(mutex: *mut c_void) -> c_int;
    /// Darwin errno accessor: C's `errno` macro is `(*__error())`.
    fn __error() -> *mut c_int;
}

/// Overwrite host errno (`errno = v`), the `MAP_FIXED` reject's only
/// write in this cluster. Duplicates slice 75 — merge at integration.
pub fn write_host_errno(value: c_int) {
    // SAFETY: `__error` always returns a valid pointer to the calling
    // thread's errno cell.
    unsafe {
        *__error() = value;
    }
}

// ---------------------------------------------------------------------------
// CPU state, defined locally for this slice (see Integration TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61` (`x[31]`, `sp`, `pc`, flags, `v[32][2]`).
/// Only `x[0..=5]`, `x[30]` (LR) and `pc` are touched by this slice.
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
// Pure decisions (hostcall.c:1792-1822 arithmetic, C-faithful)
// ---------------------------------------------------------------------------

/// Host prot for a guest prot: `cpu.x[2] & ~4ULL` — clears `PROT_EXEC`
/// and nothing else. `RX -> R`, `X-only -> PROT_NONE`, unknown bits
/// pass through. (TODO v2: two-state `NONE | RW` superset.)
pub const fn host_prot(guest_prot: u64) -> u64 {
    guest_prot & !PROT_EXEC
}

/// Host flags for guest flags: `cpu.x[3] & ~0x800ULL` — clears
/// `MAP_JIT` and nothing else.
pub const fn host_flags(guest_flags: u64) -> u64 {
    guest_flags & !MAP_JIT
}

/// The `MAP_FIXED` containment predicate (`hostcall.c:1799-1808`),
/// scanned over a region slice in C order: the *first* region that
/// overlaps `[addr, addr+len)` (wrapping end, as in C) decides —
/// contained in that one region passes, anything else that overlaps
/// is rejected. Fully disjoint passes. Tombstones (`lo == hi`) are
/// iterated exactly as C iterates them; they can therefore be the
/// misleading "first overlap" for a range ending after their `lo`.
///
/// Precondition (as at the C call site): only consulted when the
/// stripped flags carry `MAP_FIXED`.
pub fn map_fixed_is_rejected(addr: u64, len: u64, regions: &[Region]) -> bool {
    let end = addr.wrapping_add(len);
    for r in regions {
        if addr < r.hi && end > r.lo {
            return !(addr >= r.lo && end <= r.hi);
        }
    }
    false
}

/// Registration condition after a successful-looking host `mmap`:
/// `r != -1 && r > 0` on the signed `long` result — so `0` and any
/// negative other than the check are *not* registered.
pub const fn should_register(r: i64) -> bool {
    r != -1 && r > 0
}

/// Registered range for return `r`: `[r, r + len)` with wrapping
/// `u64` addition and `len` *unrounded*, exactly as
/// `add_region((uint64_t)r, (uint64_t)r + len)` in C.
/// Precondition: `should_register(r)` (so `r as u64` is positive).
pub fn registration_range(r: i64, len: u64) -> (u64, u64) {
    let lo = r as u64;
    (lo, lo.wrapping_add(len))
}

/// One host `mmap` call's arguments after stripping — guest
/// `x0..x5` = addr, len, prot, flags, fd, off with `host_prot` /
/// `host_flags` substituted for x2/x3. `fd` and `off` pass verbatim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmapCall {
    pub addr: u64,
    pub len: u64,
    pub host_prot: u64,
    pub host_flags: u64,
    pub fd: u64,
    pub off: u64,
}

/// Strip `cpu.x[2]`/`cpu.x[3]` for the host and run the `MAP_FIXED`
/// gate. `Err(EINVAL)` is the synthetic reject: C sets `errno` and
/// returns `-1` *without* calling the host and without touching the
/// registry.
pub fn prepare_guest_mmap(cpu: &Cpu, regions: &[Region]) -> Result<MmapCall, c_int> {
    let call = MmapCall {
        addr: cpu.x[0],
        len: cpu.x[1],
        host_prot: host_prot(cpu.x[2]),
        host_flags: host_flags(cpu.x[3]),
        fd: cpu.x[4],
        off: cpu.x[5],
    };
    if call.host_flags & MAP_FIXED != 0 && map_fixed_is_rejected(call.addr, call.len, regions) {
        return Err(EINVAL);
    }
    Ok(call)
}

// ---------------------------------------------------------------------------
// Handlers with injected effects (mirrors the C control flow 1:1)
// ---------------------------------------------------------------------------
//
// Each `*_with` handler takes the host call, the registry mutation,
// the `strip_pac` call and (for `mmap`) the errno write as closures,
// so the exact C ordering — check, host call, register, write x0/pc —
// is exercisable without the C globals. The `*_current` wrappers
// below bind the same bodies to the real externs.

/// Port of the `mmap` dispatch row (`hostcall.c:1792-1813`).
///
/// `regions` is the registry as scanned for the `MAP_FIXED` gate (C
/// scans `g_regions` under `g_regions_lock`, then unlocks before the
/// host call; the wrapper copies under the lock — see header).
/// On reject: `set_errno(EINVAL)`, `x0 = u64::MAX`, `pc = strip(x30)`,
/// no host call. Otherwise the host result `r` is registered iff
/// `should_register(r)`, then `x0 = r as u64`, `pc = strip(x30)`.
/// `x30` is read at the return point, as in C.
pub fn guest_mmap_with<H, A, S, E>(
    cpu: &mut Cpu,
    host_fn: *mut c_void,
    regions: &[Region],
    host_call: H,
    register: A,
    strip: S,
    set_errno: E,
) where
    H: FnOnce(*mut c_void, MmapCall) -> i64,
    A: FnOnce(u64, u64),
    S: FnOnce(u64) -> u64,
    E: FnOnce(c_int),
{
    match prepare_guest_mmap(cpu, regions) {
        Err(code) => {
            set_errno(code);
            cpu.x[0] = u64::MAX; // (uint64_t)-1
            cpu.pc = strip(cpu.x[30]);
        }
        Ok(call) => {
            let len = call.len;
            let r = host_call(host_fn, call);
            if should_register(r) {
                let (lo, hi) = registration_range(r, len);
                register(lo, hi);
            }
            cpu.x[0] = r as u64;
            cpu.pc = strip(cpu.x[30]);
        }
    }
}

/// Port of the `mprotect` dispatch row (`hostcall.c:1814-1817`):
/// registry-only in intent, a pure stub in fact — unconditional
/// `x0 = 0`, `pc = strip(x30)`; `x0..x2` are not even read. There is
/// deliberately no host-call or registry parameter: C captures `fn`
/// and ignores it, and the guest `mprotect` arguments have no effect
/// whose ordering could matter. (TODO v2: replace this body wholesale;
/// see header.)
pub fn guest_mprotect_with<S>(cpu: &mut Cpu, strip: S)
where
    S: FnOnce(u64) -> u64,
{
    cpu.x[0] = 0;
    cpu.pc = strip(cpu.x[30]);
}

/// Port of the `munmap` dispatch row (`hostcall.c:1818-1822`): host
/// call first with guest `x0`/`x1`; deregister `[x0, x0+x1)`
/// (wrapping, unrounded) iff the host returned exactly `0`; then
/// `x0 = r as u64`, `pc = strip(x30)`. C re-reads `cpu.x[0]`/`x[1]`
/// for the remove call after the host returns — the captured values
/// are identical because `tl_host_call` does not let the host callee
/// observe or mutate guest registers.
pub fn guest_munmap_with<H, R, S>(
    cpu: &mut Cpu,
    host_fn: *mut c_void,
    host_call: H,
    remove: R,
    strip: S,
) where
    H: FnOnce(*mut c_void, u64, u64) -> i64,
    R: FnOnce(u64, u64),
    S: FnOnce(u64) -> u64,
{
    let addr = cpu.x[0];
    let len = cpu.x[1];
    let r = host_call(host_fn, addr, len);
    if r == 0 {
        remove(addr, addr.wrapping_add(len));
    }
    cpu.x[0] = r as u64;
    cpu.pc = strip(cpu.x[30]);
}

/// Port of the `pthread_jit_write_protect_np` dispatch row
/// (`hostcall.c:1823-1825`): argument ignored, `x0 = 1`,
/// `pc = strip(x30)`. The `1` is inert (the SDK prototype returns
/// `void`; 43 §7) — preserved faithfully, flagged in the TODOs.
pub fn guest_pthread_jit_write_protect_np_with<S>(cpu: &mut Cpu, strip: S)
where
    S: FnOnce(u64) -> u64,
{
    cpu.x[0] = 1;
    cpu.pc = strip(cpu.x[30]);
}

// ---------------------------------------------------------------------------
// Global binding over the C tables / externs
// ---------------------------------------------------------------------------

/// RAII lock on C's `g_regions_lock` (cf. slice 56 `RegionsLockGuard`).
struct RegionsLockGuard;

impl RegionsLockGuard {
    fn lock() -> Self {
        // SAFETY: address of the C-owned mutex; locked/unlocked in pairs.
        unsafe {
            let _ = pthread_mutex_lock(ptr::addr_of_mut!(g_regions_lock).cast::<c_void>());
        }
        Self
    }
}

impl Drop for RegionsLockGuard {
    fn drop(&mut self) {
        // SAFETY: pairs with `lock()` above.
        unsafe {
            let _ = pthread_mutex_unlock(ptr::addr_of_mut!(g_regions_lock).cast::<c_void>());
        }
    }
}

/// Snapshot of `g_regions[..g_nregions]` taken under `g_regions_lock`,
/// for the `MAP_FIXED` scan. Counts are clamped defensively (C trusts
/// `0 <= n <= MAX_REGIONS`). The lock is released before any host
/// call, exactly as C unlocks after its scan (`hostcall.c:1799-1807`)
/// — holding it across `add_region` would self-deadlock.
fn regions_snapshot() -> Vec<Region> {
    let _guard = RegionsLockGuard::lock();
    // SAFETY: caller-held lock excludes concurrent mutation during the
    // copy; `g_regions` is a valid `[Region; MAX_REGIONS]` in C.
    unsafe {
        let n = ptr::addr_of!(g_nregions).read();
        let n = if n > 0 {
            (n as usize).min(MAX_REGIONS)
        } else {
            0
        };
        let table: &[Region; MAX_REGIONS] = &*ptr::addr_of!(g_regions);
        table[..n].to_vec()
    }
}

/// `guest_mmap_with` against the real `tl_host_call` / `add_region` /
/// `strip_pac_impl` / host errno. Stack args are `NULL, 0` and the
/// remaining host-call slots are `0`, as at the C call site.
pub fn guest_mmap_current(cpu: &mut Cpu, host_fn: *mut c_void) {
    let regions = regions_snapshot();
    guest_mmap_with(
        cpu,
        host_fn,
        &regions,
        |f, call| {
            // SAFETY: `f` is the resolved host `mmap` import pointer
            // from dispatch (`hostcall.c:1810`); `NULL, 0` stack args
            // match C. Guest u64 args cross as `long` bit patterns.
            unsafe {
                tl_host_call(
                    f,
                    call.addr as i64,
                    call.len as i64,
                    call.host_prot as i64,
                    call.host_flags as i64,
                    call.fd as i64,
                    call.off as i64,
                    ptr::null_mut(),
                    0,
                )
            }
        },
        |lo, hi| {
            // SAFETY: plain integers; C `add_region` locks internally.
            unsafe { add_region(lo, hi) }
        },
        |a| {
            // SAFETY: plain integer; C `strip_pac` forwards here.
            unsafe { strip_pac_impl(a) }
        },
        write_host_errno,
    );
}

/// `guest_mprotect_with` against the real `strip_pac_impl`.
pub fn guest_mprotect_current(cpu: &mut Cpu) {
    guest_mprotect_with(cpu, |a| {
        // SAFETY: plain integer; C `strip_pac` forwards here.
        unsafe { strip_pac_impl(a) }
    });
}

/// `guest_munmap_with` against the real `tl_host_call` (with the C
/// call's literal `0, 0, 0, 0` for prot/flags/fd/off) and
/// `remove_region_range`.
pub fn guest_munmap_current(cpu: &mut Cpu, host_fn: *mut c_void) {
    guest_munmap_with(
        cpu,
        host_fn,
        |f, addr, len| {
            // SAFETY: `f` is the resolved host `munmap` import
            // pointer from dispatch (`hostcall.c:1819`).
            unsafe {
                tl_host_call(
                    f,
                    addr as i64,
                    len as i64,
                    0,
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                    0,
                )
            }
        },
        |lo, hi| {
            // SAFETY: plain integers; C `remove_region_range` locks.
            unsafe { remove_region_range(lo, hi) }
        },
        |a| {
            // SAFETY: plain integer; C `strip_pac` forwards here.
            unsafe { strip_pac_impl(a) }
        },
    );
}

/// `guest_pthread_jit_write_protect_np_with` against `strip_pac_impl`.
pub fn guest_pthread_jit_write_protect_np_current(cpu: &mut Cpu) {
    guest_pthread_jit_write_protect_np_with(cpu, |a| {
        // SAFETY: plain integer; C `strip_pac` forwards here.
        unsafe { strip_pac_impl(a) }
    });
}

/// Dispatch rows for this slice, by exact name as in C's `strcmp`
/// chain (`_mmap` does *not* match here — dispatch names arrive with
/// the leading underscore already stripped, `hostcall.c:73`, and C
/// compares the bare spellings). Returns `true` iff a row fired,
/// mapping to C's `return` from `host_call_dispatch`. Every other
/// name — `madvise`, `mach_vm_*`, the `*_supported_np` /
/// `*_with_callback_np` APRR siblings — returns `false` and falls
/// through to the generic tail, exactly as in C today.
pub fn try_handle_mmap_family(name: &str, cpu: &mut Cpu, host_fn: *mut c_void) -> bool {
    match name {
        "mmap" => {
            guest_mmap_current(cpu, host_fn);
            true
        }
        "mprotect" => {
            guest_mprotect_current(cpu);
            true
        }
        "munmap" => {
            guest_munmap_current(cpu, host_fn);
            true
        }
        "pthread_jit_write_protect_np" => {
            guest_pthread_jit_write_protect_np_current(cpu);
            true
        }
        _ => false,
    }
}

/// `try_handle_mmap_family` against this thread's mirrored `CPU`.
pub fn try_handle_mmap_family_current(name: &str, host_fn: *mut c_void) -> bool {
    CPU.with(|cpu| try_handle_mmap_family(name, &mut cpu.borrow_mut(), host_fn))
}

// ---------------------------------------------------------------------------
// Tests: pure cores only. The `*_current` wrappers (C globals, host
// calls, exit(126)-at-cap inside `add_region`) are integration-only.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn cpu_with(args: [u64; 6], lr: u64) -> Cpu {
        let mut cpu = Cpu::new();
        cpu.x[..6].copy_from_slice(&args);
        cpu.x[30] = lr;
        cpu.pc = 0xDEAD_0000;
        cpu
    }

    const fn reg(lo: u64, hi: u64) -> Region {
        Region { lo, hi }
    }

    /// Test strip: low-48-bits mask (no registry), stands in for
    /// `strip_pac_impl` so `pc` assertions are exact.
    fn strip(a: u64) -> u64 {
        a & 0x0000_FFFF_FFFF_FFFF
    }

    #[test]
    fn host_prot_strips_only_prot_exec() {
        assert_eq!(host_prot(PROT_READ | PROT_WRITE | PROT_EXEC), PROT_READ | PROT_WRITE);
        assert_eq!(host_prot(PROT_READ | PROT_EXEC), PROT_READ);
        assert_eq!(host_prot(PROT_EXEC), PROT_NONE);
        assert_eq!(host_prot(PROT_NONE), PROT_NONE);
        assert_eq!(host_prot(PROT_READ | PROT_WRITE), PROT_READ | PROT_WRITE);
        // Unknown bits pass through untouched, as in C (`&~4ULL`).
        assert_eq!(host_prot(0x40 | 0b111), 0x40 | 0b011);
    }

    #[test]
    fn host_flags_strip_only_map_jit() {
        assert_eq!(host_flags(MAP_JIT | MAP_FIXED | 0x40), MAP_FIXED | 0x40);
        assert_eq!(host_flags(0x1000 | 0x2), 0x1000 | 0x2); // ANON|PRIVATE untouched
        assert_eq!(host_flags(MAP_JIT), 0);
        assert_eq!(host_flags(0), 0);
    }

    #[test]
    fn map_fixed_contained_or_disjoint_pass_partial_rejects() {
        let regions = [reg(0x1000, 0x4000), reg(0x8000, 0x9000)];
        // Contained in a single region (whole or subrange): pass.
        assert!(!map_fixed_is_rejected(0x1000, 0x3000, &regions));
        assert!(!map_fixed_is_rejected(0x2000, 0x1000, &regions));
        // Disjoint (gap, or exactly at a boundary end): pass.
        assert!(!map_fixed_is_rejected(0x4000, 0x1000, &regions));
        assert!(!map_fixed_is_rejected(0x6000, 0x1000, &regions));
        // Partial overlap of the first region hit: reject.
        assert!(map_fixed_is_rejected(0x3000, 0x2000, &regions)); // starts in, ends out
        assert!(map_fixed_is_rejected(0x0800, 0x1000, &regions)); // ends in, starts out
        assert!(map_fixed_is_rejected(0x0000, 0x9001, &regions)); // spans both regions
        // First-overlap decides even if a later region contains it:
        // [0x3800, 0x4800) hits region 0 first and is not contained.
        assert!(map_fixed_is_rejected(0x3800, 0x1000, &regions));
    }

    #[test]
    fn map_fixed_gate_iterates_tombstones_like_c() {
        // C loops over all g_nregions slots, tombstones included: a
        // tombstone [0x1000, 0x1000) is the first "overlap" for a
        // range ending past its lo, and containment fails there.
        let regions = [reg(0x1000, 0x1000), reg(0x2000, 0x4000)];
        assert!(map_fixed_is_rejected(0x0800, 0x1000, &regions));
        // A range entirely before the tombstone's lo does not reach it.
        assert!(!map_fixed_is_rejected(0x0000, 0x0800, &regions));
    }

    #[test]
    fn should_register_matches_signed_c_condition() {
        assert!(!should_register(-1));
        assert!(!should_register(0)); // C excludes a 0 return
        assert!(should_register(1));
        assert!(should_register(0x7FFF_FFFF));
        assert!(!should_register(-2));
    }

    #[test]
    fn registration_range_is_unrounded_and_wrapping() {
        assert_eq!(registration_range(0x5000, 0x1800), (0x5000, 0x6800));
        assert_eq!(registration_range(0x5000, 0), (0x5000, 0x5000));
        // C casts to u64 and adds with wraparound; pinned, not endorsed.
        assert_eq!(
            registration_range(0x1000, u64::MAX - 0x800),
            (0x1000, 0x800)
        );
    }

    #[test]
    fn prepare_strips_and_passes_fd_off_verbatim() {
        let regions = [reg(0x1000, 0x4000)];
        // fd carries V8's VM_MAKE_TAG(255) in the top bits: must not
        // be validated or altered (kernel ignores it for MAP_ANON).
        let tag_fd = 0x3FF0_0000_0000_00FFu64;
        let cpu = cpu_with(
            [0x2000, 0x1000, 0b111, MAP_JIT | 0x1000 | 0x2, tag_fd, 0x3000],
            0xABCD_0000_4000,
        );
        let call = prepare_guest_mmap(&cpu, &regions).unwrap();
        assert_eq!(
            call,
            MmapCall {
                addr: 0x2000,
                len: 0x1000,
                host_prot: 0b011,
                host_flags: 0x1000 | 0x2,
                fd: tag_fd,
                off: 0x3000,
            }
        );
    }

    #[test]
    fn prepare_map_fixed_partial_overlap_is_einval_no_call() {
        let regions = [reg(0x1000, 0x4000)];
        let cpu = cpu_with([0x3000, 0x2000, 0b011, MAP_FIXED, u64::MAX, 0], 0);
        assert_eq!(prepare_guest_mmap(&cpu, &regions), Err(EINVAL));
        // Same range without MAP_FIXED: the gate never runs.
        let cpu = cpu_with([0x3000, 0x2000, 0b011, 0, u64::MAX, 0], 0);
        assert!(prepare_guest_mmap(&cpu, &regions).is_ok());
        // MAP_JIT|MAP_FIXED: stripping JIT must not disarm the gate
        // (C tests the flag after `&~0x800`).
        let cpu = cpu_with([0x3000, 0x2000, 0b111, MAP_JIT | MAP_FIXED, 0, 0], 0);
        assert_eq!(prepare_guest_mmap(&cpu, &regions), Err(EINVAL));
    }

    #[test]
    fn mmap_with_success_registers_result_range_and_returns() {
        let regions = [reg(0x1000, 0x4000)];
        let mut cpu = cpu_with(
            [0, 0x1800, 0b111, MAP_JIT | 0x1000 | 0x2, u64::MAX, 0],
            0xABCD_0000_4000,
        );
        let seen: RefCell<Vec<MmapCall>> = RefCell::new(Vec::new());
        let added: RefCell<Vec<(u64, u64)>> = RefCell::new(Vec::new());
        guest_mmap_with(
            &mut cpu,
            ptr::null_mut(),
            &regions,
            |f, call| {
                assert!(f.is_null());
                seen.borrow_mut().push(call);
                0x5000
            },
            |lo, hi| added.borrow_mut().push((lo, hi)),
            strip,
            |_| panic!("errno must not be written on the host-call path"),
        );
        assert_eq!(
            seen.borrow().as_slice(),
            &[MmapCall {
                addr: 0,
                len: 0x1800,
                host_prot: 0b011,
                host_flags: 0x1000 | 0x2,
                fd: u64::MAX,
                off: 0,
            }]
        );
        // Registered unrounded: [r, r+len).
        assert_eq!(added.borrow().as_slice(), &[(0x5000, 0x6800)]);
        assert_eq!(cpu.x[0], 0x5000);
        assert_eq!(cpu.pc, 0x4000); // strip_pac(x30)
    }

    #[test]
    fn mmap_with_minus_one_and_zero_register_nothing() {
        for r in [-1i64, 0, -2] {
            let mut cpu = cpu_with([0, 0x1000, 0b011, 0x1000, 0, 0], 0x4000);
            let added = Cell::new(false);
            guest_mmap_with(
                &mut cpu,
                ptr::null_mut(),
                &[],
                |_, _| r,
                |_, _| added.set(true),
                strip,
                |_| panic!("errno untouched by host-call results"),
            );
            assert!(!added.get(), "r={r} must not register");
            assert_eq!(cpu.x[0], r as u64);
            assert_eq!(cpu.pc, 0x4000);
        }
    }

    #[test]
    fn mmap_with_map_fixed_reject_sets_einval_minus_one_no_host_call() {
        let regions = [reg(0x1000, 0x4000)];
        let mut cpu = cpu_with(
            [0x3000, 0x2000, 0b111, MAP_FIXED, 0, 0],
            0x1234_0000_5000,
        );
        let errno_seen = Cell::new(0);
        guest_mmap_with(
            &mut cpu,
            ptr::null_mut(),
            &regions,
            |_, _| panic!("host must not be called on MAP_FIXED reject"),
            |_, _| panic!("registry must not change on MAP_FIXED reject"),
            strip,
            |code| errno_seen.set(code),
        );
        assert_eq!(errno_seen.get(), EINVAL);
        assert_eq!(cpu.x[0], u64::MAX);
        assert_eq!(cpu.pc, 0x5000);
    }

    #[test]
    fn mprotect_with_is_unconditional_zero() {
        // Garbage addr/len/prot — every shape returns 0 in C today.
        for args in [
            [0, 0, 0],
            [0x123, 0x456, 0b111],
            [u64::MAX, u64::MAX, u64::MAX],
        ] {
            let mut cpu = cpu_with([args[0], args[1], args[2], 0, 0, 0], 0x9999_0000_6000);
            guest_mprotect_with(&mut cpu, strip);
            assert_eq!(cpu.x[0], 0);
            assert_eq!(cpu.pc, 0x6000);
        }
    }

    #[test]
    fn munmap_with_removes_only_on_host_success() {
        // Success: deregisters [x0, x0+x1) after the host call.
        let mut cpu = cpu_with([0x5000, 0x1800, 0, 0, 0, 0], 0x4000);
        let removed: RefCell<Vec<(u64, u64)>> = RefCell::new(Vec::new());
        guest_munmap_with(
            &mut cpu,
            ptr::null_mut(),
            |_, addr, len| {
                assert_eq!((addr, len), (0x5000, 0x1800));
                0
            },
            |lo, hi| removed.borrow_mut().push((lo, hi)),
            strip,
        );
        assert_eq!(removed.borrow().as_slice(), &[(0x5000, 0x6800)]);
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, 0x4000);

        // Host failure (any nonzero): no deregistration, x0 = r.
        for r in [-1i64, 5] {
            let mut cpu = cpu_with([0x5000, 0x1000, 0, 0, 0, 0], 0x4000);
            guest_munmap_with(
                &mut cpu,
                ptr::null_mut(),
                |_, _, _| r,
                |_, _| panic!("index must not be deregistered on host failure"),
                strip,
            );
            assert_eq!(cpu.x[0], r as u64);
            assert_eq!(cpu.pc, 0x4000);
        }
    }

    #[test]
    fn munmap_with_range_end_wraps_like_c() {
        let mut cpu = cpu_with([0x1000, u64::MAX, 0, 0, 0, 0], 0x4000);
        let removed: RefCell<Vec<(u64, u64)>> = RefCell::new(Vec::new());
        guest_munmap_with(
            &mut cpu,
            ptr::null_mut(),
            |_, _, _| 0,
            |lo, hi| removed.borrow_mut().push((lo, hi)),
            strip,
        );
        assert_eq!(removed.borrow().as_slice(), &[(0x1000, 0xFFF)]);
    }

    #[test]
    fn jit_write_protect_stub_returns_one() {
        let mut cpu = cpu_with([0, 0, 0, 0, 0, 0], 0x7777_0000_4000);
        guest_pthread_jit_write_protect_np_with(&mut cpu, strip);
        assert_eq!(cpu.x[0], 1);
        assert_eq!(cpu.pc, 0x4000);
    }

    #[test]
    fn dispatch_matches_exact_c_spellings_only() {
        // Names C does not intercept (generic tail / TODOs) must not
        // fire, and must leave the CPU untouched. `_mmap` is not a C
        // dispatch spelling (leading `_` is stripped upstream).
        for name in [
            "",
            "_mmap",
            "madvise",
            "mach_vm_allocate",
            "mach_vm_map",
            "mach_vm_remap",
            "mach_vm_deallocate",
            "vm_protect",
            "pthread_jit_write_protect_supported_np",
            "pthread_jit_write_with_callback_np",
            "sys_icache_invalidate",
            "mmap2",
        ] {
            let mut cpu = cpu_with([1, 2, 3, 4, 5, 6], 0x4000);
            let before = cpu;
            assert!(
                !try_handle_mmap_family(name, &mut cpu, ptr::null_mut()),
                "{name:?} must fall through as in C"
            );
            assert_eq!(cpu.x, before.x);
            assert_eq!(cpu.pc, before.pc);
        }
    }
}
