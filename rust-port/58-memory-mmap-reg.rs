//! Slice 58 — guest region registry (`memory.c`) as driven by the guest
//! `mmap` / `mprotect` / `munmap` intercepts (`hostcall.c`):
//! registration, deregistration, and the `MAP_FIXED` containment gate.
//!
//! C sources ported:
//! - `src/memory.c:31-83` — `add_region`: `hi <= lo` no-op (before the
//!   lock); sorted scan for the first slot with `hi >= lo`; overlap /
//!   adjacency merge (`slot.lo <= hi`) extending `lo`/`hi`, collapsing
//!   following slots while `next.lo <= merged.hi` (the merged `hi`
//!   grows during the collapse); cap check *after* the merge attempt,
//!   loud `exit(126)` on genuine overflow; otherwise sorted insert.
//! - `src/memory.c:85-123` — `remove_region_range`: strict-containment
//!   split (`slot.lo < lo && slot.hi > hi`, `break` after), left
//!   survivor (`hi := lo`), right survivor (`lo := hi`), else
//!   tombstone (`hi = lo`, slot retained); split at cap silently
//!   truncates to the left fragment (`memory.c:107`).
//! - `src/memory.c:125-145` — `in_regions`: binary search for the last
//!   slot with `lo <= a`, wrapping `a + sz` with the `end >= a`
//!   overflow guard; deliberately lock-free in C (preserved here).
//! - `src/tl.h:45-53` — `MAX_REGIONS 65536`, `Region { lo, hi }`,
//!   `g_regions` / `g_nregions` / `g_regions_lock` externs and the
//!   registry prototypes; `:28-29` `tl_host_call`; `:56-58` `strip_pac`
//!   (slice 54); `:61-62` `Cpu` layout.
//! - `src/hostcall.c:1792-1813` — `mmap` intercept: strip `PROT_EXEC`
//!   (`&~4`) and `MAP_JIT` (`&~0x800`) for the host call; `MAP_FIXED`
//!   containment scan under `g_regions_lock` (first overlapping slot
//!   decides; partial overlap -> host `errno = EINVAL`, `x0 = -1`, no
//!   host call); host call via `tl_host_call(fn, x0, len, prot, flags,
//!   x4, x5, NULL, 0)`; iff `r != -1 && r > 0`, `add_region(r, r+len)`
//!   with `len` unrounded; `x0 = (uint64_t)r`, `pc = strip_pac(x30)`.
//! - `src/hostcall.c:1814-1817` — `mprotect` intercept: unconditional
//!   stub, `x0 = 0`, `pc = strip_pac(x30)`; no argument is read, no
//!   host call, host pages stay RW, `errno` untouched.
//! - `src/hostcall.c:1818-1822` — `munmap` intercept: host call first
//!   (`tl_host_call(fn, x0, x1, 0, 0, 0, 0, NULL, 0)`); iff `r == 0`,
//!   `remove_region_range(x0, x0 + x1)`; `x0 = (uint64_t)r`,
//!   `pc = strip_pac(x30)`.
//! - `src/memory.c:27-29` — registry storage declarations, bound via
//!   the extern block in the global wrappers below (storage stays
//!   C-owned until cutover; see TODOs).
//!
//! Internal (non-guest) `add_region` call sites, read for context and
//! served by the global `add_region` wrapper at integration — not
//! ported here: `hostcall.c:468-470` (8 MiB IMP stack), `:1402-1403`
//! (`ensure_handler_stack`), `:1458-1460` (`tl_tlv_bootstrap_impl`
//! block; the `calloc` fallback is *not* registered), `:2198-2201`
//! (guest thread stack; teardown at `:2214` host-`munmap`s *without*
//! deregistering), `main.c:132-135` (main guest stack), `loader.c:
//! 269-273` (segments, via host `MAP_FIXED` + `mprotect` + register).
//!
//! Behaviour preserved verbatim (do not "fix" while integrating):
//! - `MAP_FIXED` gate: regions scanned in slot order, tombstones
//!   included; the *first* overlapping slot decides — contained in
//!   that one slot passes whatever its kind (no kind column exists),
//!   disjoint passes, partial overlap of the first hit rejects with
//!   no host call and no registry change. `a + len` is wrapping `u64`
//!   arithmetic, so an overflowing range can pass as "contained".
//! - The lock is released after the scan and before the host call
//!   (holding it across `tl_host_call` / `add_region` would deadlock
//!   and would close C's check-then-register race window).
//! - Host prot clears *only* `PROT_EXEC`; host flags clear *only*
//!   `MAP_JIT`; `fd`/`off` (incl. V8's `VM_MAKE_TAG(255)` pseudo-fd)
//!   pass through untouched. No `len == 0`, alignment, overflow, or
//!   prot-bit validation anywhere in the three handlers.
//! - Registration iff signed `long r != -1 && r > 0` (a `0` return
//!   registers nothing); range `[r, r+len)` wrapping, unrounded. At
//!   registry cap C `exit(126)`s *after* the host mapping succeeded.
//! - `remove_region_range` has no empty-range guard: literally in C,
//!   removing `[p, p)` strictly inside a region splits it at `p`
//!   (pinned by a test; callers pass `len > 0` in practice).
//! - Tombstones are never reclaimed or compacted in C — a re-`add`
//!   overlapping a tombstone slot merges into it incidentally.
//!   Splitting at cap keeps only the left fragment, silently.
//! - `in_regions` never locks (race preserved); `sz == 0` at a slot's
//!   `lo` (tombstone included) still matches, exactly as in C.
//! - `munmap` deregisters only after a successful host unmap
//!   (registry-lags-host window preserved), range `x0 .. x0+x1`
//!   wrapping, re-read from `cpu` after the host call as in C.
//! - `mprotect` returns 0 for every argument shape, including zero
//!   length, unaligned, overflow, and unregistered ranges.
//! - Error convention: `x0 = (uint64_t)r` verbatim on every path,
//!   `pc = strip_pac(x30)`; the only synthetic errno write in this
//!   cluster is the `MAP_FIXED` reject (host `*__error()`, slice 75).
//!
//! Deviations from a literal transcription (each flagged in code):
//! - The pure core returns `Err(RegistryFull)` instead of exiting;
//!   the fatal policy (exact C diagnostic, exit 126) lives in one
//!   global wrapper (`region_registry_full`), called after unlock.
//! - The global binding clamps `g_nregions` to `[0, MAX_REGIONS]`
//!   when syncing (C trusts the invariant); the pure core trusts its
//!   slice length as capacity.
//!
//! Not ported from `memory.c` (other slices own them): `fault_handler`,
//! `rd_mem` / `wr_mem`, `strip_pac_impl` (slice 54), the trace globals.
//! There is no `SYS_mmap`/`SYS_munmap`/`SYS_mprotect` case in
//! `svc_emulate` (interp.c) — raw-svc guests are unaffected here.
//!
//! Integration TODOs:
//! 1. Cut over `add_region` / `remove_region_range` / `in_regions`
//!     atomically from `memory.c` to this slice (or slice 56 — pick
//!     one; 56 is the spec version with a live counter, tombstone
//!     reclaim/compaction, and a locking `in_regions`, 58 is the
//!     faithful-C baseline they deviate from). Do not run C and Rust
//!     versions against the same table in between. When storage moves
//!     to Rust, replace `memory.c:27-29` and the extern block below
//!     with Rust-owned storage; merge the locally defined `Cpu`/`CPU`
//!     and errno helpers with slices 01/54/75, and the intercept
//!     wrappers with slice 74 (which binds the same rows to extern
//!     `add_region`/`remove_region_range` — at cutover bind it to this
//!     registry instead of keeping two sets).
//! 2. Hook `guest_mmap_current` / `guest_mprotect_current` /
//!     `guest_munmap_current` into `host_call_dispatch` at the C
//!     positions (`hostcall.c:1792-1822`); `true`-equivalent here is
//!     simply that the handler ran (C `return`s from dispatch).
//! 3. Errno: writes go to the host thread cell (`__error`), as in C
//!     today. A guest errno cell (`agents-next/46`, slice 75) must
//!     replace `write_host_errno` at the `MAP_FIXED` reject.
//! 4. Registry v2 (specs only, deliberately not implemented):
//!    prot/kind columns, `len`/overflow/prot validation, page-rounded
//!    registration, cap preflight before the host call, a real
//!    `mprotect`, `munmap` deregister-first ordering, and a locking
//!    `in_regions`. The specs (`agents-next/02`, `43`) disagree on
//!    several policies; resolve before touching the preserved
//!    behaviours above.
//! 5. Registration-site migration: guest thread teardown
//!     (`hostcall.c:2214`) must `remove_region_range` after its host
//!     `munmap` succeeds or one slot leaks per thread; similarly audit
//!     the loader/main-stack sites listed in the header.

use std::cell::RefCell;
use std::ffi::{c_int, c_void};
use std::io::Write as _;
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (tl.h:45, Darwin <sys/mman.h> / <sys/errno.h> spellings, as in C)
// ---------------------------------------------------------------------------

/// `tl.h:45` `#define MAX_REGIONS 65536`.
pub const MAX_REGIONS: usize = 65_536;
/// Registry exhaustion exit code (`memory.c:73` `exit(126)`).
pub const EXIT_REGISTRY_FULL: c_int = 126;
/// `PROT_EXEC` — the bit stripped for the host mapping (`&~4ULL`).
pub const PROT_EXEC: u64 = 4;
/// `MAP_FIXED` — the flag that arms the containment check (`0x10`).
pub const MAP_FIXED: u64 = 0x10;
/// `MAP_JIT` — the flag stripped for the host mapping (`&~0x800ULL`).
pub const MAP_JIT: u64 = 0x800;
/// `EINVAL` (Darwin numbering). Written to host errno by the
/// `MAP_FIXED` reject only.
pub const EINVAL: c_int = 22;

// ---------------------------------------------------------------------------
// Region entry (tl.h:46) and C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// `tl.h:46` `typedef struct { uint64_t lo, hi; } Region;` — a half-open
/// guest interval `[lo, hi)`; presence-only (no prot/kind columns
/// today). `lo == hi` is a tombstone left by `remove_region_range`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub lo: u64,
    pub hi: u64,
}

impl Region {
    pub const fn new(lo: u64, hi: u64) -> Self {
        Self { lo, hi }
    }

    /// Tombstone: the empty interval `lo == hi` retained by removal.
    pub const fn is_tombstone(&self) -> bool {
        self.lo == self.hi
    }
}

/// Opaque `pthread_mutex_t` (storage stays C-owned; we take its address).
pub type PthreadMutex = c_void;

extern "C" {
    // Registry storage owned by memory.c:27-29 (see TODO 1).
    pub static mut g_regions: [Region; MAX_REGIONS];
    pub static mut g_nregions: c_int;
    pub static mut g_regions_lock: PthreadMutex;

    // tl.h:28 — long tl_host_call(void*, long x6, uint64_t*, long).
    // Darwin LP64: C `long` is `i64`; guest `u64` args cross as bit
    // patterns via `as` casts in the wrappers below, as in C.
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
    /// `memory.c:181` via `tl.h:58` — conditional PAC strip (slice 54).
    fn strip_pac_impl(a: u64) -> u64;

    fn pthread_mutex_lock(mutex: *mut c_void) -> c_int;
    fn pthread_mutex_unlock(mutex: *mut c_void) -> c_int;
    /// Darwin errno accessor: C's `errno` macro is `(*__error())`.
    fn __error() -> *mut c_int;
    /// libc `exit(126)` on the registry-full path (`memory.c:73`).
    fn exit(status: c_int) -> !;
}

/// Address of the host thread's errno cell. Every guest `errno`
/// access today lands here (no guest cell in C; slice 75 / TODO 3).
pub fn host_errno_ptr() -> *mut c_int {
    // SAFETY: `__error` always returns a valid pointer to the calling
    // thread's errno cell.
    unsafe { __error() }
}

/// Current host errno (`*__error()`).
pub fn read_host_errno() -> c_int {
    // SAFETY: see `host_errno_ptr`.
    unsafe { *__error() }
}

/// Overwrite host errno (`errno = v`): the `MAP_FIXED` reject's only
/// write in this cluster. Duplicates slice 75 — merge at integration.
pub fn write_host_errno(value: c_int) {
    // SAFETY: see `host_errno_ptr`.
    unsafe { *__error() = value }
}

// ---------------------------------------------------------------------------
// CPU state, defined locally for this slice (see Integration TODO 1)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61` (`x[31]`, `sp`, `pc`, flags `N,Z,C,V`,
/// `v[32][2]` — field names adjusted). Only `x[0..=5]`, `x[30]` (LR)
/// and `pc` are touched by this slice.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub flag_n: bool,
    pub flag_z: bool,
    pub flag_c: bool,
    pub flag_v: bool,
    pub simd: [[u64; 2]; 32],
}

impl Cpu {
    pub const fn new() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            flag_n: false,
            flag_z: false,
            flag_c: false,
            flag_v: false,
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
// Core registry over a borrowed slot slice (capacity = slice length)
// ---------------------------------------------------------------------------
//
// `RegionRegistry` is a literal transcription of `memory.c:31-145`:
// sorted slots with tombstones retained, only the slot count is kept
// (C has no live counter), mutations are the caller's locking concern
// (the C functions lock internally; the global wrappers below do).
// The single deviation is policy: a would-be `exit(126)` is returned
// as `Err(RegistryFull)` so tests can exercise cap paths.

/// What a failed insert was rejected for, at the moment of failure:
/// the capacity (slice length; `MAX_REGIONS` in the global table) and
/// the rejected range's `lo` — everything C's diagnostic prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegistryFull {
    pub cap: usize,
    pub lo: u64,
}

/// Outcome of a successful `add_region` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddOutcome {
    /// `hi <= lo`: C no-op return, before any lock/scan.
    Empty,
    /// Merged into the first overlapping/adjacent slot (and collapsed
    /// any following slots it now overlapped). Works at cap.
    Merged,
    /// Fresh slot inserted at the sorted position.
    Inserted,
}

/// Verdict of the `MAP_FIXED` containment scan (`hostcall.c:1796-1808`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapFixedVerdict {
    /// No slot overlaps `[addr, addr+len)` (wrapping end, as in C).
    Clear,
    /// The first overlapping slot contains the whole range.
    Contained,
    /// The first overlapping slot does not contain the range:
    /// C rejects with synthetic `EINVAL` / `-1`.
    PartialOverlap,
}

impl MapFixedVerdict {
    pub const fn is_rejected(self) -> bool {
        matches!(self, MapFixedVerdict::PartialOverlap)
    }
}

pub struct RegionRegistry<'a> {
    slots: &'a mut [Region],
    nregions: usize,
}

impl<'a> RegionRegistry<'a> {
    /// Empty registry over `slots` (capacity = `slots.len()`).
    pub fn new(slots: &'a mut [Region]) -> Self {
        Self {
            slots,
            nregions: 0,
        }
    }

    /// Registry over an existing table with `nregions` slots in use
    /// (clamped to the slice; the global binding clamps `g_nregions`
    /// the same way — see the flagged deviation in the header).
    pub fn with_nregions(slots: &'a mut [Region], nregions: usize) -> Self {
        let nregions = nregions.min(slots.len());
        Self {
            slots,
            nregions,
        }
    }

    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Slots in use, live + tombstones (`g_nregions`).
    pub fn nregions(&self) -> usize {
        self.nregions
    }

    /// The occupied slots, live and tombstone, in sorted order.
    pub fn occupied(&self) -> &[Region] {
        &self.slots[..self.nregions]
    }

    /// Port of `add_region` (`memory.c:31-83`).
    ///
    /// Literal C order: empty-range check; linear scan for the first
    /// slot not entirely before `lo` (`slot.hi < lo`); if that slot's
    /// `lo <= hi`, merge (extend both ends toward the new range) and
    /// collapse following slots while `next.lo <= merged.hi`, with
    /// `merged.hi` growing as slots are absorbed; only if no merge
    /// happened and the table is full, `Err(RegistryFull)`.
    pub fn add_region(&mut self, lo: u64, hi: u64) -> Result<AddOutcome, RegistryFull> {
        if hi <= lo {
            return Ok(AddOutcome::Empty);
        }
        // memory.c:41 — first slot with `hi >= lo`.
        let mut i = 0usize;
        while i < self.nregions && self.slots[i].hi < lo {
            i += 1;
        }
        if i < self.nregions && self.slots[i].lo <= hi {
            if lo < self.slots[i].lo {
                self.slots[i].lo = lo;
            }
            if hi > self.slots[i].hi {
                self.slots[i].hi = hi;
            }
            // memory.c:51-59 — collapse following overlapped slots;
            // the condition re-reads the (growing) merged `hi`.
            while i + 1 < self.nregions && self.slots[i + 1].lo <= self.slots[i].hi {
                if self.slots[i + 1].hi > self.slots[i].hi {
                    self.slots[i].hi = self.slots[i + 1].hi;
                }
                if i + 2 < self.nregions {
                    self.slots.copy_within(i + 2..self.nregions, i + 1);
                }
                self.nregions -= 1;
                self.slots[self.nregions] = Region::default();
            }
            return Ok(AddOutcome::Merged);
        }
        if self.nregions >= self.capacity() {
            return Err(RegistryFull {
                cap: self.capacity(),
                lo,
            });
        }
        // memory.c:77-79 — sorted insert at `i`.
        self.slots.copy_within(i..self.nregions, i + 1);
        self.slots[i] = Region { lo, hi };
        self.nregions += 1;
        Ok(AddOutcome::Inserted)
    }

    /// Port of `remove_region_range` (`memory.c:85-123`).
    ///
    /// Literal C: every slot is visited (no early exit except the
    /// split `break`); a slot disjoint from `[lo, hi)` is skipped; a
    /// slot strictly containing the range splits (or truncates at
    /// cap) and ends the scan; otherwise the slot is trimmed from
    /// the left, trimmed from the right, or fully covered and
    /// tombstoned (`hi = lo`). No empty-range guard — see header.
    pub fn remove_region_range(&mut self, lo: u64, hi: u64) {
        let mut i = 0usize;
        while i < self.nregions {
            let region = self.slots[i];
            if region.hi <= lo || region.lo >= hi {
                i += 1;
                continue;
            }
            if region.lo < lo && region.hi > hi {
                // Split: keep `[slot.lo, lo)`, insert `[hi, slot.hi)`.
                if self.nregions < self.capacity() {
                    // memory.c:99 — shift tail right by one slot.
                    self.slots.copy_within(i + 1..self.nregions, i + 2);
                    self.slots[i + 1] = Region {
                        lo: hi,
                        hi: region.hi,
                    };
                    self.slots[i].hi = lo;
                    self.nregions += 1;
                } else {
                    // memory.c:107 — at cap C silently drops the
                    // right fragment. Preserved, not fixed.
                    self.slots[i].hi = lo;
                }
                break;
            }
            if region.lo < lo {
                self.slots[i].hi = lo;
            } else if region.hi > hi {
                self.slots[i].lo = hi;
            } else {
                // Full cover: tombstone, slot retained (keeps sort).
                self.slots[i].hi = self.slots[i].lo;
            }
            i += 1;
        }
    }

    /// Port of `in_regions` (`memory.c:125-145`): binary search for
    /// the last slot with `lo <= addr`; the candidate matches iff
    /// the wrapping end `addr + size` does not overflow and lands at
    /// or before its `hi`. Lock-free in C — callers needing a stable
    /// view must synchronise externally.
    pub fn in_regions(&self, addr: u64, size: u64) -> bool {
        let mut lo_i: isize = 0;
        let mut hi_i: isize = self.nregions as isize - 1;
        let mut cand: Option<usize> = None;
        while lo_i <= hi_i {
            let mid_signed = lo_i + (hi_i - lo_i) / 2;
            let mid = mid_signed as usize;
            if self.slots[mid].lo <= addr {
                cand = Some(mid);
                lo_i = mid_signed + 1;
            } else {
                hi_i = mid_signed - 1;
            }
        }
        let Some(cand) = cand else {
            return false;
        };
        let end = addr.wrapping_add(size);
        end >= addr && end <= self.slots[cand].hi
    }

    /// The `MAP_FIXED` scan of `hostcall.c:1799-1807` over the
    /// occupied slots: the first slot overlapping `[addr, addr+len)`
    /// (wrapping end; overlap means `addr < slot.hi && end >
    /// slot.lo`, tombstones included) decides — `Contained` iff it
    /// also satisfies `addr >= slot.lo && end <= slot.hi`.
    /// Precondition (as at the C call site): only consulted when the
    /// stripped flags carry `MAP_FIXED`.
    pub fn map_fixed_check(&self, addr: u64, len: u64) -> MapFixedVerdict {
        let end = addr.wrapping_add(len);
        for slot in self.occupied() {
            if addr < slot.hi && end > slot.lo {
                return if addr >= slot.lo && end <= slot.hi {
                    MapFixedVerdict::Contained
                } else {
                    MapFixedVerdict::PartialOverlap
                };
            }
        }
        MapFixedVerdict::Clear
    }
}

// ---------------------------------------------------------------------------
// Intercepts with injected effects (mirrors hostcall.c:1792-1822 1:1)
// ---------------------------------------------------------------------------

/// Port of the `mmap` dispatch row (`hostcall.c:1792-1813`) against an
/// explicit registry. `host_call` stands in for
/// `tl_host_call(fn, ..., NULL, 0)`; `strip` for `strip_pac`.
///
/// Ordering as in C: strip prot/flags; if `MAP_FIXED` (on the stripped
/// flags) and the registry check rejects, write host `EINVAL`, set
/// `x0 = -1`, `pc = strip(x30)`, and return without calling the host
/// or touching the registry. Otherwise call the host, register
/// `[r, r+len)` iff `r != -1 && r > 0`, then `x0 = r`, `pc =
/// strip(x30)` — with `x30` read at the return point, as in C.
///
/// `Err(RegistryFull)` propagates the case where C `exit(126)`s
/// inside `add_region` after a successful host call (cap reached, no
/// merge possible); `x0`/`pc` are unwritten on that path (the C
/// process is dead by then). The global wrapper below turns this
/// into the C exit.
pub fn guest_mmap_with<H, S>(
    cpu: &mut Cpu,
    reg: &mut RegionRegistry<'_>,
    host_fn: *mut c_void,
    host_call: H,
    strip: S,
) -> Result<(), RegistryFull>
where
    H: FnOnce(*mut c_void, u64, u64, u64, u64, u64, u64) -> i64,
    S: FnOnce(u64) -> u64,
{
    let len = cpu.x[1];
    let prot = cpu.x[2] & !PROT_EXEC; // hostcall.c:1794, strip PROT_EXEC
    let flags = cpu.x[3] & !MAP_JIT; // hostcall.c:1795, strip MAP_JIT
    if flags & MAP_FIXED != 0 && reg.map_fixed_check(cpu.x[0], len).is_rejected() {
        write_host_errno(EINVAL);
        cpu.x[0] = u64::MAX; // (uint64_t)-1
        cpu.pc = strip(cpu.x[30]);
        return Ok(());
    }
    let r = host_call(host_fn, cpu.x[0], len, prot, flags, cpu.x[4], cpu.x[5]);
    if r != -1 && r > 0 {
        let lo = r as u64;
        reg.add_region(lo, lo.wrapping_add(len))?;
    }
    cpu.x[0] = r as u64;
    cpu.pc = strip(cpu.x[30]);
    Ok(())
}

/// Port of the `mprotect` dispatch row (`hostcall.c:1814-1817`):
/// registry-only in intent, a pure stub in fact — unconditional
/// `x0 = 0`, `pc = strip(x30)`. `x0..x2` are not read; there is no
/// host-call or registry parameter because C has neither effect.
pub fn guest_mprotect_with<S>(cpu: &mut Cpu, strip: S)
where
    S: FnOnce(u64) -> u64,
{
    cpu.x[0] = 0;
    cpu.pc = strip(cpu.x[30]);
}

/// Port of the `munmap` dispatch row (`hostcall.c:1818-1822`): host
/// call first with guest `x0`/`x1`; deregister `[x0, x0+x1)`
/// (wrapping, unrounded, re-read from `cpu` after the call exactly
/// as C re-reads `cpu.x[0]`/`cpu.x[1]`) iff the host returned
/// exactly `0`; then `x0 = r`, `pc = strip(x30)`.
pub fn guest_munmap_with<H, S>(
    cpu: &mut Cpu,
    reg: &mut RegionRegistry<'_>,
    host_fn: *mut c_void,
    host_call: H,
    strip: S,
) where
    H: FnOnce(*mut c_void, u64, u64) -> i64,
    S: FnOnce(u64) -> u64,
{
    let r = host_call(host_fn, cpu.x[0], cpu.x[1]);
    if r == 0 {
        reg.remove_region_range(cpu.x[0], cpu.x[0].wrapping_add(cpu.x[1]));
    }
    cpu.x[0] = r as u64;
    cpu.pc = strip(cpu.x[30]);
}

// ---------------------------------------------------------------------------
// Global binding over the C tables (lock windows and fatal policy)
// ---------------------------------------------------------------------------

/// RAII lock on C's `g_regions_lock` (cf. slices 01/56/74).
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

/// Borrow the C table as a slice. SAFETY: callers hold `g_regions_lock`
/// for the borrow's use; `g_regions` is a valid `[Region; MAX_REGIONS]`.
fn global_slots() -> &'static mut [Region] {
    unsafe { &mut *ptr::addr_of_mut!(g_regions) }
}

/// Sync `g_nregions` in from the C global, clamped to `[0, MAX_REGIONS]`
/// (flagged deviation: C trusts `0 <= g_nregions <= MAX_REGIONS`).
fn registry_from_globals(slots: &'static mut [Region]) -> RegionRegistry<'static> {
    // SAFETY: caller holds `g_regions_lock`, or accepts the same
    // quiescence C's own unlocked readers assume (see `in_regions`).
    let raw = unsafe { ptr::addr_of!(g_nregions).read() };
    let n = if raw > 0 {
        (raw as usize).min(MAX_REGIONS)
    } else {
        0
    };
    RegionRegistry::with_nregions(slots, n)
}

/// Write `g_nregions` back. SAFETY: caller holds `g_regions_lock`.
fn sync_nregions(reg: &RegionRegistry<'_>) {
    unsafe {
        ptr::addr_of_mut!(g_nregions).write(reg.nregions() as c_int);
    }
}

/// C `printf("%#llx", v)` rendering: `0x…` lowercase, plain `0` for
/// zero (the `#` flag adds the prefix only for non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// The one loud-fatal path (`memory.c:69-73`): exact C diagnostic,
/// printed after the lock is released. Precondition: caller has
/// already dropped `RegionsLockGuard`.
fn region_registry_full(full: RegistryFull) -> ! {
    eprintln!(
        "tl-run: guest region registry full ({} regions) at {}",
        full.cap,
        c_hex(full.lo)
    );
    let _ = std::io::stderr().flush();
    let _ = std::io::stdout().flush();
    // SAFETY: plain exit-code call, as in C.
    unsafe { exit(EXIT_REGISTRY_FULL) }
}

/// Port of `add_region` (`memory.c:31-83`) against the C tables.
/// The `hi <= lo` check precedes the lock, as in C; a merge succeeds
/// even at cap; genuine overflow unlocks, prints, and exits 126.
pub fn add_region(lo: u64, hi: u64) {
    if hi <= lo {
        return;
    }
    let guard = RegionsLockGuard::lock();
    let mut reg = registry_from_globals(global_slots());
    match reg.add_region(lo, hi) {
        Ok(_) => {
            sync_nregions(&reg);
            drop(guard);
        }
        Err(full) => {
            sync_nregions(&reg);
            drop(guard); // unlock before dying, as in C
            region_registry_full(full);
        }
    }
}

/// Port of `remove_region_range` (`memory.c:85-123`) against the C
/// tables. Host-first pairing is the caller's obligation: only call
/// after a successful host `munmap` (see `guest_munmap_current`).
pub fn remove_region_range(lo: u64, hi: u64) {
    let guard = RegionsLockGuard::lock();
    let mut reg = registry_from_globals(global_slots());
    reg.remove_region_range(lo, hi);
    sync_nregions(&reg);
    drop(guard);
}

/// Port of `in_regions` (`memory.c:125-145`) against the C tables,
/// lock-free exactly as in C: `g_nregions` and the slots are read
/// with plain loads, the candidate slot's fields being re-read per
/// comparison, mirroring C's racy reads (documented in the header;
/// a locking query is a v2 TODO, not this slice).
pub fn in_regions(addr: u64, size: u64) -> bool {
    // SAFETY: `g_nregions` is a plain C `int`; the clamped count keeps
    // every slot index below inside the `[Region; MAX_REGIONS]` table.
    let raw = unsafe { ptr::addr_of!(g_nregions).read() };
    let n = if raw > 0 {
        (raw as usize).min(MAX_REGIONS)
    } else {
        0
    };
    let base = ptr::addr_of!(g_regions).cast::<Region>();
    let mut lo_i: isize = 0;
    let mut hi_i: isize = n as isize - 1;
    let mut cand: Option<usize> = None;
    while lo_i <= hi_i {
        let mid_signed = lo_i + (hi_i - lo_i) / 2;
        let mid = mid_signed as usize;
        // SAFETY: `mid < n <= MAX_REGIONS`, so the slot exists; the
        // value copy mirrors C's plain `g_regions[mid].lo` load.
        let mid_lo = unsafe { (*base.add(mid)).lo };
        if mid_lo <= addr {
            cand = Some(mid);
            lo_i = mid_signed + 1;
        } else {
            hi_i = mid_signed - 1;
        }
    }
    let Some(cand) = cand else {
        return false;
    };
    // SAFETY: `cand < n <= MAX_REGIONS`, as above.
    let cand_hi = unsafe { (*base.add(cand)).hi };
    let end = addr.wrapping_add(size);
    end >= addr && end <= cand_hi
}

// ---------------------------------------------------------------------------
// Global intercept wrappers (real tl_host_call / registry / strip_pac)
// ---------------------------------------------------------------------------
//
// Lock windows mirror C exactly: the `MAP_FIXED` scan runs under
// `g_regions_lock`, the lock is released *before* `tl_host_call`, and
// registration re-locks inside `add_region`. The scan reads the
// locked table in place (no snapshot copy).

/// `guest_mmap_with` against the real globals. At registry cap the C
/// `exit(126)` fires inside `add_region` below, after the host
/// mapping has already succeeded — as in C.
pub fn guest_mmap_current(cpu: &mut Cpu, host_fn: *mut c_void) {
    let len = cpu.x[1];
    let prot = cpu.x[2] & !PROT_EXEC;
    let flags = cpu.x[3] & !MAP_JIT;
    if flags & MAP_FIXED != 0 {
        let verdict = {
            let _guard = RegionsLockGuard::lock();
            let reg = registry_from_globals(global_slots());
            reg.map_fixed_check(cpu.x[0], len)
            // `_guard` drops here: unlocked before the host call.
        };
        if verdict.is_rejected() {
            write_host_errno(EINVAL);
            cpu.x[0] = u64::MAX;
            // SAFETY: plain integer; C `strip_pac` forwards here.
            cpu.pc = unsafe { strip_pac_impl(cpu.x[30]) };
            return;
        }
    }
    // SAFETY: `host_fn` is the resolved host `mmap` import pointer
    // from dispatch (`hostcall.c:1810`); NULL/0 stack args match C.
    // Guest u64 args cross as `long` bit patterns.
    let r = unsafe {
        tl_host_call(
            host_fn,
            cpu.x[0] as i64,
            len as i64,
            prot as i64,
            flags as i64,
            cpu.x[4] as i64,
            cpu.x[5] as i64,
            ptr::null_mut(),
            0,
        )
    };
    if r != -1 && r > 0 {
        let lo = r as u64;
        add_region(lo, lo.wrapping_add(len));
    }
    cpu.x[0] = r as u64;
    // SAFETY: plain integer; C `strip_pac` forwards here.
    cpu.pc = unsafe { strip_pac_impl(cpu.x[30]) };
}

/// `guest_mprotect_with` against the real `strip_pac_impl`.
pub fn guest_mprotect_current(cpu: &mut Cpu) {
    cpu.x[0] = 0;
    // SAFETY: plain integer; C `strip_pac` forwards here.
    cpu.pc = unsafe { strip_pac_impl(cpu.x[30]) };
}

/// `guest_munmap_with` against the real globals, including C's
/// literal `0, 0, 0, 0` for prot/flags/fd/off and the post-call
/// re-read of `cpu.x[0]`/`cpu.x[1]` for the deregistration range.
pub fn guest_munmap_current(cpu: &mut Cpu, host_fn: *mut c_void) {
    // SAFETY: `host_fn` is the resolved host `munmap` import pointer
    // from dispatch (`hostcall.c:1819`); NULL/0 stack args match C.
    let r = unsafe {
        tl_host_call(
            host_fn,
            cpu.x[0] as i64,
            cpu.x[1] as i64,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            0,
        )
    };
    if r == 0 {
        remove_region_range(cpu.x[0], cpu.x[0].wrapping_add(cpu.x[1]));
    }
    cpu.x[0] = r as u64;
    // SAFETY: plain integer; C `strip_pac` forwards here.
    cpu.pc = unsafe { strip_pac_impl(cpu.x[30]) };
}

/// `guest_mmap_current` against this thread's mirrored `CPU`.
pub fn guest_mmap_thread_cpu(host_fn: *mut c_void) {
    CPU.with(|cpu| guest_mmap_current(&mut cpu.borrow_mut(), host_fn));
}

/// `guest_munmap_current` against this thread's mirrored `CPU`.
pub fn guest_munmap_thread_cpu(host_fn: *mut c_void) {
    CPU.with(|cpu| guest_munmap_current(&mut cpu.borrow_mut(), host_fn));
}

/// `guest_mprotect_current` against this thread's mirrored `CPU`.
pub fn guest_mprotect_thread_cpu() {
    CPU.with(|cpu| guest_mprotect_current(&mut cpu.borrow_mut()));
}

// ---------------------------------------------------------------------------
// Tests: pure core + intercept cores over slice-backed registries.
// The `*_current` wrappers (C globals, exit(126)-at-cap inside the
// global `add_region`) are integration-only.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn reg<const N: usize>(slots: &mut [Region; N]) -> RegionRegistry<'_> {
        RegionRegistry::new(slots)
    }

    fn cpu_with(args: [u64; 6], lr: u64) -> Cpu {
        let mut cpu = Cpu::new();
        cpu.x[..6].copy_from_slice(&args);
        cpu.x[30] = lr;
        cpu.pc = 0xDEAD_0000;
        cpu
    }

    /// Test strip: low-48-bits mask (no registry), stands in for
    /// `strip_pac_impl` so `pc` assertions are exact.
    fn strip(a: u64) -> u64 {
        a & 0x0000_FFFF_FFFF_FFFF
    }

    #[test]
    fn add_inserts_sorted_merges_adjacent_and_collapses() {
        let mut backing = [Region::default(); 4];
        let mut r = reg(&mut backing);
        // Empty ranges are C no-ops, in both directions.
        assert_eq!(r.add_region(0x5000, 0x5000).unwrap(), AddOutcome::Empty);
        assert_eq!(r.add_region(0x6000, 0x5000).unwrap(), AddOutcome::Empty);
        assert_eq!(r.add_region(0x3000, 0x4000).unwrap(), AddOutcome::Inserted);
        assert_eq!(r.add_region(0x1000, 0x2000).unwrap(), AddOutcome::Inserted);
        assert_eq!(
            r.occupied(),
            &[Region::new(0x1000, 0x2000), Region::new(0x3000, 0x4000)]
        );
        // Adjacent on both sides: merges slot 0, the growing hi then
        // absorbs slot 1 (memory.c:51 collapse loop).
        assert_eq!(r.add_region(0x2000, 0x3000).unwrap(), AddOutcome::Merged);
        assert_eq!(r.occupied(), &[Region::new(0x1000, 0x4000)]);
        assert_eq!(r.nregions(), 1);
        assert!(r.in_regions(0x3FFF, 1));
        assert!(!r.in_regions(0x4000, 1));
    }

    #[test]
    fn add_merge_succeeds_at_cap_insert_at_cap_is_registry_full() {
        let mut backing = [Region::default(); 2];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x2000).unwrap();
        r.add_region(0x3000, 0x4000).unwrap();
        // Genuine overflow: Err, table untouched (C would exit 126).
        let err = r.add_region(0x5000, 0x6000).unwrap_err();
        assert_eq!(err, RegistryFull { cap: 2, lo: 0x5000 });
        assert_eq!(
            r.occupied(),
            &[Region::new(0x1000, 0x2000), Region::new(0x3000, 0x4000)]
        );
        // The cap check comes after the merge attempt (memory.c:43
        // before :67), so a bridging add still succeeds at cap.
        assert_eq!(r.add_region(0x2000, 0x3000).unwrap(), AddOutcome::Merged);
        assert_eq!(r.occupied(), &[Region::new(0x1000, 0x4000)]);
    }

    #[test]
    fn remove_left_right_and_full_cover_tombstone() {
        let mut backing = [Region::default(); 4];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x2000).unwrap();
        r.add_region(0x3000, 0x4000).unwrap();
        r.add_region(0x5000, 0x6000).unwrap();
        // One removal spanning all three: left survivor, tombstone
        // (slot retained), right survivor.
        r.remove_region_range(0x1800, 0x5800);
        assert_eq!(
            r.occupied(),
            &[
                Region::new(0x1000, 0x1800),
                Region::new(0x3000, 0x3000),
                Region::new(0x5800, 0x6000),
            ]
        );
        assert!(r.occupied()[1].is_tombstone());
        // Removing over the tombstone again leaves it tombstoned.
        r.remove_region_range(0x3000, 0x4000);
        assert_eq!(r.occupied()[1], Region::new(0x3000, 0x3000));
        assert_eq!(r.nregions(), 3);
    }

    #[test]
    fn remove_interior_splits_and_at_cap_truncates() {
        // Interior hole with a free slot: split into two regions.
        let mut backing = [Region::default(); 3];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x4000).unwrap();
        r.remove_region_range(0x2000, 0x3000);
        assert_eq!(
            r.occupied(),
            &[Region::new(0x1000, 0x2000), Region::new(0x3000, 0x4000)]
        );

        // Same split at cap: memory.c:107 keeps only the left
        // fragment, silently. Pinned here; do not "fix" (slice 56 /
        // registry v2 own that change).
        let mut backing = [Region::default(); 2];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x4000).unwrap();
        r.add_region(0x5000, 0x6000).unwrap();
        r.remove_region_range(0x2000, 0x3000);
        assert_eq!(
            r.occupied(),
            &[Region::new(0x1000, 0x2000), Region::new(0x5000, 0x6000)]
        );
        assert_eq!(r.nregions(), 2);
    }

    #[test]
    fn remove_empty_range_splits_like_literal_c() {
        // C has no `len == 0` guard in remove_region_range: an empty
        // range strictly inside a region satisfies the split test
        // (memory.c:93) and splits it at that point. Real callers
        // pass len > 0; the behaviour is pinned, not endorsed.
        let mut backing = [Region::default(); 3];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x3000).unwrap();
        r.remove_region_range(0x2000, 0x2000);
        assert_eq!(
            r.occupied(),
            &[Region::new(0x1000, 0x2000), Region::new(0x2000, 0x3000)]
        );
    }

    #[test]
    fn tombstone_merge_and_in_regions_edges() {
        let mut backing = [Region::default(); 3];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x2000).unwrap();
        r.add_region(0x3000, 0x4000).unwrap();
        r.remove_region_range(0x1000, 0x2000);
        assert_eq!(r.occupied()[0], Region::new(0x1000, 0x1000));
        // Tombstone never matches sz >= 1; sz == 0 at its lo does
        // (memory.c:141-143 overflow-guarded formula, preserved).
        assert!(!r.in_regions(0x1000, 1));
        assert!(r.in_regions(0x1000, 0));
        assert!(!r.in_regions(0x1000, 0x1000));
        assert!(r.in_regions(0x3000, 1));
        // Wrapping end is rejected, as in C.
        assert!(!r.in_regions(0x1000, u64::MAX));
        // Re-adding at the tombstone merges into its slot in place
        // (C has no deliberate reclaim; the merge test hits it).
        assert_eq!(r.add_region(0x1000, 0x1800).unwrap(), AddOutcome::Merged);
        assert_eq!(
            r.occupied(),
            &[Region::new(0x1000, 0x1800), Region::new(0x3000, 0x4000)]
        );
        assert!(r.in_regions(0x1000, 1));
    }

    #[test]
    fn map_fixed_first_overlap_decides_including_tombstones_and_wrap() {
        let mut backing = [Region::default(); 3];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x4000).unwrap();
        r.add_region(0x8000, 0x9000).unwrap();
        // Disjoint and fully contained pass.
        assert_eq!(r.map_fixed_check(0x6000, 0x1000), MapFixedVerdict::Clear);
        assert_eq!(r.map_fixed_check(0x4000, 0x1000), MapFixedVerdict::Clear);
        assert_eq!(r.map_fixed_check(0x2000, 0x1000), MapFixedVerdict::Contained);
        // Partial overlaps of the first hit reject.
        assert_eq!(r.map_fixed_check(0x3000, 0x2000), MapFixedVerdict::PartialOverlap);
        assert_eq!(r.map_fixed_check(0x0800, 0x1000), MapFixedVerdict::PartialOverlap);
        assert_eq!(r.map_fixed_check(0x0000, 0x9001), MapFixedVerdict::PartialOverlap);
        // Wrapping end (hostcall.c:1801-1803 arithmetic): end wraps
        // to 0x2000, which reads as contained. Pinned C quirk.
        assert_eq!(
            r.map_fixed_check(0x3000, u64::MAX - 0xFFF),
            MapFixedVerdict::Contained
        );

        // Tombstones are scanned like any slot: the tombstone at
        // 0x1000 is the first "overlap" for a range ending past it.
        let mut backing = [Region::default(); 3];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x2000).unwrap();
        r.add_region(0x3000, 0x4000).unwrap(); // gap: no adjacency merge
        r.remove_region_range(0x1000, 0x2000);
        assert_eq!(r.occupied()[0], Region::new(0x1000, 0x1000));
        assert_eq!(r.map_fixed_check(0x0800, 0x1000), MapFixedVerdict::PartialOverlap);
        assert_eq!(r.map_fixed_check(0x0000, 0x0800), MapFixedVerdict::Clear);
    }

    #[test]
    fn mmap_with_success_strips_registers_and_returns() {
        let mut backing = [Region::default(); 4];
        let mut r = reg(&mut backing);
        let tag_fd = 0x3FF0_0000_0000_00FFu64; // VM_MAKE_TAG(255), verbatim
        let mut cpu = cpu_with(
            [0, 0x1800, 0b111, MAP_JIT | 0x1000 | 0x2, tag_fd, 0x3000],
            0xABCD_0000_0000_4000,
        );
        let seen: RefCell<Vec<(u64, u64, u64, u64, u64, u64)>> = RefCell::new(Vec::new());
        let out = guest_mmap_with(
            &mut cpu,
            &mut r,
            ptr::null_mut(),
            |f, addr, len, prot, flags, fd, off| {
                assert!(f.is_null(), "test host_fn sentinel");
                // Only PROT_EXEC and MAP_JIT are stripped.
                assert_eq!((prot, flags, fd, off), (0b011, 0x1000 | 0x2, tag_fd, 0x3000));
                seen.borrow_mut().push((addr, len, prot, flags, fd, off));
                0x5000
            },
            strip,
        );
        assert_eq!(out, Ok(()));
        assert_eq!(seen.borrow().len(), 1);
        // Registered unrounded: [r, r+len).
        assert_eq!(r.occupied(), &[Region::new(0x5000, 0x6800)]);
        assert_eq!(cpu.x[0], 0x5000);
        assert_eq!(cpu.pc, 0x4000);
    }

    #[test]
    fn mmap_with_map_fixed_reject_is_einval_minus_one_no_host_call() {
        let mut backing = [Region::default(); 2];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x4000).unwrap();
        let mut cpu = cpu_with([0x3000, 0x2000, 0b111, MAP_FIXED, 0, 0], 0x1234_0000_0000_5000);
        write_host_errno(0);
        let out = guest_mmap_with(
            &mut cpu,
            &mut r,
            ptr::null_mut(),
            |_, _, _, _, _, _, _| panic!("host must not be called on MAP_FIXED reject"),
            strip,
        );
        assert_eq!(out, Ok(()));
        assert_eq!(read_host_errno(), EINVAL);
        assert_eq!(cpu.x[0], u64::MAX);
        assert_eq!(cpu.pc, 0x5000);
        assert_eq!(r.occupied(), &[Region::new(0x1000, 0x4000)]);
        write_host_errno(0); // leave the host cell as found
    }

    #[test]
    fn mmap_with_nonpositive_results_register_nothing() {
        // Signed C condition `r != -1 && r > 0`: -1 (failure), 0, and
        // any other negative all skip registration.
        for ret in [-1i64, 0, -2] {
            let mut backing = [Region::default(); 2];
            let mut r = reg(&mut backing);
            let mut cpu = cpu_with([0, 0x1000, 0b011, 0x1000, 0, 0], 0x9999_0000_0000_4000);
            let out = guest_mmap_with(&mut cpu, &mut r, ptr::null_mut(), |_, _, _, _, _, _, _| ret, strip);
            assert_eq!(out, Ok(()));
            assert!(r.occupied().is_empty(), "r={ret} must not register");
            assert_eq!(cpu.x[0], ret as u64);
            assert_eq!(cpu.pc, 0x4000);
        }
        // Positive r with len == 0: host called, but add_region's
        // hi <= lo no-op registers nothing (C: no len validation).
        let mut backing = [Region::default(); 2];
        let mut r = reg(&mut backing);
        let mut cpu = cpu_with([0, 0, 0b011, 0x1000, 0, 0], 0x4000);
        let out = guest_mmap_with(&mut cpu, &mut r, ptr::null_mut(), |_, _, _, _, _, _, _| 0x5000, strip);
        assert_eq!(out, Ok(()));
        assert!(r.occupied().is_empty());
        assert_eq!(cpu.x[0], 0x5000);
    }

    #[test]
    fn mmap_with_registry_full_propagates_before_x0_pc_write() {
        // Cap 1, disjoint host result: C dies with exit(126) inside
        // add_region; the core surfaces Err and leaves x0/pc as they
        // were (the global wrapper performs the exit instead).
        let mut backing = [Region::default(); 1];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x2000).unwrap();
        let mut cpu = cpu_with([0x9000, 0x1000, 0b011, 0x1000, 0, 0], 0x4000);
        let out = guest_mmap_with(
            &mut cpu,
            &mut r,
            ptr::null_mut(),
            |_, _, _, _, _, _, _| 0x5000,
            strip,
        );
        assert_eq!(out, Err(RegistryFull { cap: 1, lo: 0x5000 }));
        assert_eq!(cpu.x[0], 0x9000);
        assert_eq!(cpu.pc, 0xDEAD_0000);
        assert_eq!(r.occupied(), &[Region::new(0x1000, 0x2000)]);
    }

    #[test]
    fn munmap_with_deregisters_only_on_host_success() {
        // Success: host first, then the real registry splits.
        let mut backing = [Region::default(); 3];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x4000).unwrap();
        let mut cpu = cpu_with([0x2000, 0x1000, 0, 0, 0, 0], 0x7777_0000_0000_4000);
        guest_munmap_with(
            &mut cpu,
            &mut r,
            ptr::null_mut(),
            |_, addr, len| {
                assert_eq!((addr, len), (0x2000, 0x1000));
                0
            },
            strip,
        );
        assert_eq!(
            r.occupied(),
            &[Region::new(0x1000, 0x2000), Region::new(0x3000, 0x4000)]
        );
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, 0x4000);

        // Host failure (any nonzero): registry untouched, x0 = r.
        for ret in [-1i64, 5] {
            let mut backing = [Region::default(); 2];
            let mut r = reg(&mut backing);
            r.add_region(0x1000, 0x4000).unwrap();
            let mut cpu = cpu_with([0x2000, 0x1000, 0, 0, 0, 0], 0x4000);
            guest_munmap_with(&mut cpu, &mut r, ptr::null_mut(), |_, _, _| ret, strip);
            assert_eq!(r.occupied(), &[Region::new(0x1000, 0x4000)]);
            assert_eq!(cpu.x[0], ret as u64);
            assert_eq!(cpu.pc, 0x4000);
        }
    }

    #[test]
    fn munmap_with_wrapping_range_end_removes_nothing() {
        // len = u64::MAX wraps the end to 0xFFF; remove_region_range
        // (0x1000, 0xFFF) then matches no slot (slot.lo >= hi), so
        // the registry is unchanged despite host success. Pinned
        // literal-C behaviour (hostcall.c:1820 + memory.c:91).
        let mut backing = [Region::default(); 2];
        let mut r = reg(&mut backing);
        r.add_region(0x1000, 0x4000).unwrap();
        let mut cpu = cpu_with([0x1000, u64::MAX, 0, 0, 0, 0], 0x4000);
        guest_munmap_with(&mut cpu, &mut r, ptr::null_mut(), |_, _, _| 0, strip);
        assert_eq!(r.occupied(), &[Region::new(0x1000, 0x4000)]);
        assert_eq!(cpu.x[0], 0);
    }

    #[test]
    fn mprotect_with_is_unconditional_zero_and_reads_no_args() {
        for args in [
            [0u64, 0, 0],
            [0x123, 0x456, 0b111],
            [u64::MAX, u64::MAX, u64::MAX],
        ] {
            let mut cpu = cpu_with([args[0], args[1], args[2], 9, 9, 9], 0x9999_0000_0000_6000);
            guest_mprotect_with(&mut cpu, strip);
            assert_eq!(cpu.x[0], 0);
            assert_eq!(cpu.pc, 0x6000);
            // Arguments untouched: the stub reads none of them.
            assert_eq!(cpu.x[1], args[1]);
            assert_eq!(cpu.x[2], args[2]);
        }
    }

    #[test]
    fn c_hex_matches_printf_hash_llx() {
        assert_eq!(c_hex(0), "0");
        assert_eq!(c_hex(0x1000), "0x1000");
        assert_eq!(c_hex(0xDEAD_BEEF), "0xdeadbeef");
    }
}
