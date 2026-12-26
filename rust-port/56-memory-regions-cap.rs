//! Slice 56 — guest region registry cap: counters, tombstone reuse,
//! loud fatal on exhaustion (`MAX_REGIONS`, exit 126).
//!
//! C sources ported:
//! - `src/memory.c:27-29` — registry storage declarations referenced:
//!   `Region g_regions[MAX_REGIONS]`, `g_nregions`, `g_regions_lock`
//!   (storage stays C-owned for now; see TODOs).
//! - `src/memory.c:31-83` — `add_region`: `hi <= lo` no-op, sorted insert
//!   with overlap/adjacency merge and following-region collapse, cap
//!   check after merge, loud fatal `exit(126)` on genuine overflow.
//! - `src/memory.c:85-123` — `remove_region_range`: left/right survivor,
//!   interior split, full-cover tombstone (`hi = lo`, slot retained).
//! - `src/memory.c:125-145` — `in_regions`: binary search for the last
//!   slot with `lo <= a`, wrapping `a + sz` overflow guard.
//! - `src/tl.h:45-49` — `MAX_REGIONS 65536`, `Region { lo, hi }`,
//!   `g_regions` / `g_nregions` / `g_regions_lock` externs.
//! - Call-site context only (not ported): `src/hostcall.c:1799-1807`
//!   locks `g_regions_lock` itself for the `MAP_FIXED` containment scan;
//!   guest `munmap`/`mmap` handlers pair host calls with registry calls.
//!
//! Spec ported: `agents-next/48-region-cap.md` (slice 56 here):
//! - §3.1 cap 256 -> 65536, static array, no runtime env knob;
//! - §3.2 counters `g_nregions` (slots) + new `g_nlive_regions` (live),
//!   tombstones computed as `slots - live`, invariants 1-3;
//! - §3.3 `add_region` order merge -> reclaim tombstone -> compact ->
//!   insert -> loud fatal `op=add` (merge must succeed even at cap);
//! - §3.4 one fatal helper for add and split, diagnostic naming
//!   cap/live/slots/tombstones/op/rejected range, exit 126, never
//!   guest-visible ENOMEM, diagnostic distinct from the fetch-check 126;
//! - §3.5 tombstone transitions on `munmap`, compaction only at cap
//!   when a slot is needed, one trace line under `TL_TRACE_IMPORTS=1`;
//! - §3.6 split capacity checked before mutating, fatal `op=split`;
//! - §3.7 all mutations under `g_regions_lock`, `in_regions` now takes
//!   the lock; gates R1-R6 / work items RC1-RC5 mapped in comments.
//!
//! Deviations from current C (each also marked `DEVIATION:` in code;
//! these are spec requirements RC2-RC5, not transcription):
//! - D1 counters: C has only `g_nregions` (slots incl. tombstones).
//!   Rust adds `g_nlive_regions`; tombstones are computed, never stored.
//! - D2 fatal text: C prints `guest region registry full (%d regions)
//!   at %#llx` on add-overflow only. Rust prints the §3.4 format with
//!   cap/live/slots/tombstones/op/rejected range, on add and split.
//! - D3 split at cap: C silently truncates (`memory.c:107` keeps only
//!   the left fragment). Rust compacts if tombstones exist, else dies
//!   loud as `op=split` before touching the entry (§3.6, gate R3 twin).
//! - D4 tombstone reclaim/compaction: C never deliberately reclaims
//!   (only incidental merge overlap) and has no compaction. Rust adds
//!   §3.3 step 2 reclaim-in-place and step 3 at-cap compaction (§3.5).
//! - D5 `in_regions` locking: C searches unlocked (race flagged in
//!   spec §2/§3.7). Rust takes `g_regions_lock`; callers must not
//!   already hold it (deadlock audit TODO below).
//! - D6 (minor) empty removal `lo >= hi` is a no-op here. Literal C
//!   would spuriously split a region straddling the empty point;
//!   the spec's remove table assumes a non-empty `[c, d)` and real
//!   callers (`munmap` len > 0) never pass an empty range.
//!
//! Preserved from C: cap 65536 and exit 126; merge-before-cap-check
//! (merging works at cap and frees slots); tombstone = empty slot
//! `lo == hi` kept in sorted position; `hi <= lo` add is a no-op;
//! the overflow-guarded `contains` formula including its `sz == 0`
//! edge; host-first pairing remains the caller's obligation (§3.5).
//!
//! Integration TODOs:
//! 1. Cut over `add_region` / `remove_region_range` / `in_regions`
//!     atomically from `memory.c` to this slice. Do not run C and Rust
//!     versions against the same table in between: C does not update
//!     `g_nlive_regions`, so the counter would desync. When registry
//!     storage moves to Rust, replace `memory.c:27-29` definitions and
//!     the extern block below with Rust-owned storage (no duplicates).
//!    `g_nlive_regions` is already defined in Rust (new symbol, §3.2);
//!    do not also define it in C. It starts at 0 matching the empty
//!    BSS table at process start.
//! 2. Fixture cap override (§3.1, RC1): production `MAX_REGIONS` is a
//!     fixed const here; gates R2/R3/R5 build tiny caps
//!     (`-DTL_MAX_REGIONS=64` etc. in C). Wire a build-time cfg/const
//!     override at integration (no runtime env knob, per spec). The
//!     core below already takes any slice length as capacity, so the
//!     unit tests exercise tiny caps without any override.
//! 3. G3/RC5 pairing (not in `memory.c`, out of this slice): guest
//!     thread stack teardown must call `remove_region_range` after its
//!     host `munmap` succeeds, or one live slot leaks per thread
//!     (gate R5). Same pairing for TLS teardown when it lands.
//! 4. §3.7 deadlock audit for the now-locking `in_regions`: verify no
//!     caller holds `g_regions_lock` across it — notably the
//!     `MAP_FIXED` containment scan (`hostcall.c:1799`, acquires and
//!     releases independently today) and `strip_pac_impl`
//!     (`memory.c:181`, slice 54, calls `in_regions` unlocked today).
//!     Internal locked callers must use `RegionRegistry::contains`.
//! 5. Registry v2 follow-ons deliberately out of scope (§3.1/§6):
//!    prot/kind columns (tombstone reclaim must then stamp the new
//!    region's prot/kind), dynamic grow-or-fatal, guest-visible
//!    ENOMEM with host rollback. Counter/invariant shape survives.

use std::ffi::{c_int, c_void};
use std::io::Write as _;
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (tl.h:45; spec §3.1, §3.4)
// ---------------------------------------------------------------------------

/// `tl.h:45` `#define MAX_REGIONS 65536` — raised from 256 by the spec
/// (256 was exhausted by ~300 `MAP_FIXED` commits; see spec §1).
/// Build-time fixture override is TODO 2 above.
pub const MAX_REGIONS: usize = 65_536;

/// Registry exhaustion is a labelled `tl`-internal fatal, exit 126
/// (spec §3.4) — deliberately the same code as the interpreter fetch
/// check, but with lexically distinct text so logs separate by grep.
pub const EXIT_REGISTRY_FULL: c_int = 126;

/// `op=` tag for the insert path (spec §3.3 step 5).
pub const REGISTRY_FULL_OP_ADD: &str = "add";
/// `op=` tag for the interior-split path (spec §3.6).
pub const REGISTRY_FULL_OP_SPLIT: &str = "split";

// ---------------------------------------------------------------------------
// Region entry (tl.h:46) and C interop declarations (std only)
// ---------------------------------------------------------------------------

/// `tl.h:46` `typedef struct { uint64_t lo, hi; } Region;` —
/// a half-open guest interval `[lo, hi)`. A tombstone is the empty
/// interval `lo == hi` retained at its former `lo` (spec §3.2 inv. 2).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub lo: u64,
    pub hi: u64,
}

impl Region {
    /// Live entries satisfy `lo < hi`; tombstones satisfy `lo == hi`.
    pub const fn is_live(&self) -> bool {
        self.lo < self.hi
    }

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
    /// `memory.c` trace flag (`tl.h:38`): gates the compaction log line.
    pub static mut g_trace_imports: bool;

    pub fn pthread_mutex_lock(mutex: *mut c_void) -> c_int;
    pub fn pthread_mutex_unlock(mutex: *mut c_void) -> c_int;
}

/// NEW counter (spec §3.2, RC2): live entries only. C has no such
/// symbol — `g_nregions` alone conflates live slots with tombstones,
/// which is gap G4 (logs could not tell leak from exhaustion).
/// Tombstones are always computed as `slots - live`, never stored.
/// Defined in Rust (see TODO 1); every wrapper below keeps it in sync
/// with `g_nregions` inside the same critical section (§3.2 inv. 3).
#[no_mangle]
pub static mut g_nlive_regions: c_int = 0;

// ---------------------------------------------------------------------------
// Counters snapshot and the loud-fatal record (§3.2, §3.4)
// ---------------------------------------------------------------------------

/// Point-in-time counter snapshot for diagnostics. `tombstones` is
/// materialised here only for printing; the registry never stores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionCounters {
    pub cap: usize,
    pub slots: usize,
    pub live: usize,
    pub tombstones: usize,
}

/// Everything the fatal diagnostic needs, captured under the lock
/// before anything is mutated on the failing path (§3.4 atomicity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegistryFull {
    pub op: &'static str,
    pub rejected_lo: u64,
    pub rejected_hi: u64,
    pub cap: usize,
    pub live: usize,
    pub slots: usize,
}

impl RegistryFull {
    pub fn tombstones(&self) -> usize {
        self.slots - self.live
    }

    pub fn counters(&self) -> RegionCounters {
        RegionCounters {
            cap: self.cap,
            slots: self.slots,
            live: self.live,
            tombstones: self.tombstones(),
        }
    }
}

/// What an `add` did, in spec §3.3 step order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddKind {
    /// `hi <= lo`: no-op return, as in C — not an allocation failure.
    Empty,
    /// Step 1: merged into/overlapping a live region (works at cap).
    Merged,
    /// Step 2: reused a tombstone slot in place (+live only).
    ReclaimedTombstone,
    /// Step 4: inserted a fresh slot at the sorted position (+slots,+live).
    Inserted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddOutcome {
    pub kind: AddKind,
    /// Tombstones compacted away by step 3 on this call (0 unless the
    /// table was at cap with tombstones present). The global wrapper
    /// logs this under `TL_TRACE_IMPORTS=1` (§3.5).
    pub compacted_tombstones: usize,
}

/// Summary of one `remove_range` call (spec §3.5 table).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemoveOutcome {
    /// Full-cover live regions turned into tombstones (-live each).
    pub tombstoned: usize,
    /// An interior hole split one live region into two (+live, +slots
    /// unless a slot was first reclaimed by compaction).
    pub split: bool,
    /// Tombstones compacted away to make room for the split (§3.6).
    pub compacted_tombstones: usize,
}

// ---------------------------------------------------------------------------
// Core registry over a borrowed slot slice (capacity = slice length)
// ---------------------------------------------------------------------------
//
// `RegionRegistry` is the cap logic of slice 56 as safe Rust: counters
// live in the struct, every transition updates both in the same call
// (§3.2 inv. 3), and exhaustion is returned as `RegistryFull` instead
// of exiting, so the fatal policy (unlock, print, exit 126) stays in
// exactly one wrapper below. The global wrappers build one of these
// over the C tables; unit tests build one over a tiny array, which is
// how gates R2/R3/R4/R5 are exercised without a build-time cap knob.
//
// Invariants (spec §3.2, asserted in debug builds):
// 1. slots[..nslots] sorted by `lo`, `lo` non-decreasing, live
//    intervals non-overlapping;
// 2. tombstones are empty intervals at their former `lo`, interleaved
//    consistently (`prev.hi <= tomb.lo <= next.lo`);
// 3. `nlive <= nslots <= capacity`, and `nlive` equals the number of
//    live slots in `slots[..nslots]` (checked by construction).

pub struct RegionRegistry<'a> {
    slots: &'a mut [Region],
    nslots: usize,
    nlive: usize,
}

impl<'a> RegionRegistry<'a> {
    /// Empty registry over `slots` (capacity = `slots.len()`).
    pub fn new(slots: &'a mut [Region]) -> Self {
        Self {
            slots,
            nslots: 0,
            nlive: 0,
        }
    }

    /// Registry over an existing table with pre-loaded counters.
    /// The global wrappers use this after syncing in `g_nregions` /
    /// `g_nlive_regions`; counts are clamped to the slice as a
    /// defensive measure (C trusts its invariants; see wrappers).
    pub fn with_counts(slots: &'a mut [Region], nslots: usize, nlive: usize) -> Self {
        let nslots = nslots.min(slots.len());
        let nlive = nlive.min(nslots);
        Self {
            slots,
            nslots,
            nlive,
        }
    }

    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Slots in use, live + tombstones (`g_nregions`).
    pub fn nslots(&self) -> usize {
        self.nslots
    }

    /// Live entries only (`g_nlive_regions`).
    pub fn nlive(&self) -> usize {
        self.nlive
    }

    /// Tombstones = slots - live, computed never stored (§3.2).
    pub fn tombstones(&self) -> usize {
        self.nslots - self.nlive
    }

    pub fn counters(&self) -> RegionCounters {
        RegionCounters {
            cap: self.capacity(),
            slots: self.nslots,
            live: self.nlive,
            tombstones: self.tombstones(),
        }
    }

    /// The occupied slots, live and tombstone, in sorted order.
    pub fn occupied(&self) -> &[Region] {
        &self.slots[..self.nslots]
    }

    fn full(&self, op: &'static str, rejected_lo: u64, rejected_hi: u64) -> RegistryFull {
        RegistryFull {
            op,
            rejected_lo,
            rejected_hi,
            cap: self.capacity(),
            live: self.nlive,
            slots: self.nslots,
        }
    }

    /// Shift-remove slot `idx`, applying §3.2 counter effects:
    /// -slots always, -live only if the removed slot was live
    /// (merge-collapse of a tombstone frees a slot but no live count).
    fn remove_slot(&mut self, idx: usize) {
        debug_assert!(idx < self.nslots);
        let was_live = self.slots[idx].is_live();
        if idx + 1 < self.nslots {
            self.slots.copy_within(idx + 1..self.nslots, idx);
        }
        self.nslots -= 1;
        self.slots[self.nslots] = Region::default();
        if was_live {
            self.nlive -= 1;
        }
    }

    /// Insert `region` at sorted position `idx` (+slots, +live).
    /// Caller guarantees a free slot.
    fn insert_slot(&mut self, idx: usize, region: Region) {
        debug_assert!(self.nslots < self.capacity());
        debug_assert!(idx <= self.nslots);
        if idx < self.nslots {
            self.slots.copy_within(idx..self.nslots, idx + 1);
        }
        self.slots[idx] = region;
        self.nslots += 1;
        self.nlive += 1;
    }

    /// Stable left-pack of live entries, zeroing the tail;
    /// `g_nregions = g_nlive_regions` afterwards (spec §3.5).
    /// Returns the number of tombstones reclaimed.
    ///
    /// Named `*_locked` for the spec's C shape: the global binding
    /// calls this only under `g_regions_lock`. Triggered only when a
    /// slot is needed at cap (§3.3 step 3 / §3.6) — never periodically.
    pub fn compact_regions_locked(&mut self) -> usize {
        let reclaimed = self.tombstones();
        let mut write = 0usize;
        for read in 0..self.nslots {
            if self.slots[read].is_live() {
                if write != read {
                    self.slots[write] = self.slots[read];
                }
                write += 1;
            }
        }
        debug_assert_eq!(write, self.nlive);
        for slot in &mut self.slots[write..self.nslots] {
            *slot = Region::default();
        }
        self.nslots = self.nlive;
        self.debug_assert_invariants();
        reclaimed
    }

    /// `add_region` (memory.c:31-83) in spec §3.3 order:
    /// merge -> reclaim tombstone -> compact -> insert -> `Err(full)`.
    ///
    /// DEVIATION (D4): steps 2-3 reclaim/compact do not exist in C.
    /// DEVIATION (D1/D2): counter effects and the `op=add` record.
    pub fn add(&mut self, lo: u64, hi: u64) -> Result<AddOutcome, RegistryFull> {
        if hi <= lo {
            return Ok(AddOutcome {
                kind: AddKind::Empty,
                compacted_tombstones: 0,
            });
        }
        // Slot `hi` values are non-decreasing under the invariants
        // (tombstone hi == its lo sits between its neighbours), so
        // partition_point finds C's scan position: first slot not
        // entirely before `lo` (memory.c:41).
        let i = self.slots[..self.nslots].partition_point(|s| s.hi < lo);

        // Steps 1-2: overlap/adjacency with slot i, live or tombstone.
        // C merges when `g_regions[i].lo <= hi` (memory.c:43) — with
        // `<=` on both sides this covers overlap and adjacency.
        // A tombstone at i necessarily has `lo <= tomb.lo` (its
        // hi == lo >= requested lo) and candidate `tomb.lo <= hi`,
        // i.e. the merged span covers the tombstone's lo — exactly
        // the §3.3 step-2 reclaim condition (re-mmap at a just-
        // munmap'd VA). Reusing it in place is +live only. A live
        // candidate instead collapses following overlapped slots,
        // including any covered tombstones (§3.3 step 1 collapse).
        if i < self.nslots && self.slots[i].lo <= hi {
            let first_is_tombstone = self.slots[i].is_tombstone();
            let merged_lo = lo.min(self.slots[i].lo);
            let mut merged_hi = hi.max(self.slots[i].hi);
            while i + 1 < self.nslots && self.slots[i + 1].lo <= merged_hi {
                if self.slots[i + 1].hi > merged_hi {
                    merged_hi = self.slots[i + 1].hi;
                }
                self.remove_slot(i + 1);
            }
            if first_is_tombstone {
                // Reclaim: same slot, becomes live (§3.2 inv. 3).
                self.nlive += 1;
            }
            self.slots[i] = Region {
                lo: merged_lo,
                hi: merged_hi,
            };
            self.debug_assert_invariants();
            return Ok(AddOutcome {
                kind: if first_is_tombstone {
                    AddKind::ReclaimedTombstone
                } else {
                    AddKind::Merged
                },
                compacted_tombstones: 0,
            });
        }

        // No slot overlaps: a covered tombstone would have been the
        // candidate above, so steps 3-4 remain.
        let mut compacted_tombstones = 0usize;
        let mut insert_at = i;
        if self.nslots == self.capacity() {
            // Step 3: compact once, then retry as insert.
            if self.tombstones() == 0 {
                // Step 5: loud fatal, nothing mutated on this path.
                return Err(self.full(REGISTRY_FULL_OP_ADD, lo, hi));
            }
            compacted_tombstones = self.compact_regions_locked();
            insert_at = self.slots[..self.nslots].partition_point(|s| s.hi < lo);
        }
        // Step 4: insert at the sorted position.
        self.insert_slot(insert_at, Region { lo, hi });
        self.debug_assert_invariants();
        Ok(AddOutcome {
            kind: AddKind::Inserted,
            compacted_tombstones,
        })
    }

    /// `remove_region_range` (memory.c:85-123) per the §3.5 table:
    /// full cover -> tombstone (-live), right/left survivor in place,
    /// interior hole -> split. DEVIATION (D3): at-cap split compacts
    /// or fails loud as `op=split` instead of C's silent truncation.
    /// DEVIATION (D6): empty range is a no-op.
    pub fn remove_range(&mut self, lo: u64, hi: u64) -> Result<RemoveOutcome, RegistryFull> {
        let mut outcome = RemoveOutcome::default();
        if hi <= lo {
            return Ok(outcome);
        }
        let mut i = 0usize;
        while i < self.nslots {
            let s = self.slots[i];
            // Tombstones inside the range must be skipped, not
            // re-tombstoned: C's counter-free code made that a no-op,
            // but with counters it would double-count -live (D1).
            if !s.is_live() || s.hi <= lo || s.lo >= hi {
                i += 1;
                continue;
            }
            let (a, b) = (s.lo, s.hi);
            if lo <= a && hi >= b {
                // Full cover: tombstone, slot retained (§3.5).
                self.slots[i].hi = self.slots[i].lo;
                self.nlive -= 1;
                outcome.tombstoned += 1;
                i += 1;
            } else if lo <= a {
                // Right survivor: lo := hi, same slot, no counter change.
                self.slots[i].lo = hi;
                i += 1;
            } else if hi >= b {
                // Left survivor: hi := lo, same slot, no counter change.
                self.slots[i].hi = lo;
                i += 1;
            } else {
                // Interior hole a < lo < hi < b: the only remove case
                // needing a slot (§3.6). This region is necessarily
                // the sole overlapped live region, so checking here —
                // before touching this entry — is "before mutating".
                if self.nslots == self.capacity() {
                    // DEVIATION (D3): all-live at cap -> fatal op=split,
                    // rejected range is the unsplit region [a, b).
                    if self.tombstones() == 0 {
                        return Err(self.full(REGISTRY_FULL_OP_SPLIT, a, b));
                    }
                    // Compact, then split. Compaction left-packs live
                    // entries, so this region moves to its live rank:
                    // the count of live slots before it (it is live).
                    let new_i = self.slots[..i]
                        .iter()
                        .filter(|r| r.is_live())
                        .count();
                    outcome.compacted_tombstones += self.compact_regions_locked();
                    i = new_i;
                    debug_assert_eq!(self.slots[i].lo, a);
                    debug_assert_eq!(self.slots[i].hi, b);
                }
                if i + 1 < self.nslots {
                    self.slots.copy_within(i + 1..self.nslots, i + 2);
                }
                self.slots[i + 1] = Region { lo: hi, hi: b };
                self.slots[i].hi = lo;
                self.nslots += 1;
                self.nlive += 1;
                outcome.split = true;
                break;
            }
        }
        self.debug_assert_invariants();
        Ok(outcome)
    }

    /// `in_regions` core (memory.c:125-145) without locking: the last
    /// slot with `lo <= addr` is the candidate; the range must end
    /// (wrapping, overflow-guarded exactly as C) at or before its hi.
    /// A tombstone candidate therefore never matches for `sz >= 1`,
    /// including `addr == tombstone.lo` (§3.2 inv. 2). The `sz == 0`
    /// edge (`addr == tombstone.lo` matching) is preserved from C.
    pub fn contains(&self, addr: u64, size: u64) -> bool {
        let idx = self.slots[..self.nslots].partition_point(|s| s.lo <= addr);
        if idx == 0 {
            return false;
        }
        let cand = &self.slots[idx - 1];
        let end = addr.wrapping_add(size);
        end >= addr && end <= cand.hi
    }

    fn debug_assert_invariants(&self) {
        debug_assert!(self.nlive <= self.nslots);
        debug_assert!(self.nslots <= self.capacity());
        let mut live = 0usize;
        let mut prev: Option<Region> = None;
        for s in self.occupied() {
            debug_assert!(s.lo <= s.hi, "slot lo <= hi");
            if s.is_live() {
                live += 1;
            }
            if let Some(p) = prev {
                debug_assert!(p.lo <= s.lo, "slots sorted by lo");
                debug_assert!(p.hi <= s.lo, "slots non-overlapping, tombstones interleaved");
            }
            prev = Some(*s);
        }
        debug_assert_eq!(live, self.nlive, "live counter matches table");
    }
}

// ---------------------------------------------------------------------------
// Global binding over the C tables (lock, sync counters, fatal policy)
// ---------------------------------------------------------------------------

/// RAII lock on C's `g_regions_lock` (cf. slice 01 `ImportsLockGuard`).
/// The fatal path drops this guard explicitly before dying, mirroring
/// the C helper's unlock-before-exit (§3.4): `process::exit` runs no
/// destructors, so the drop must be explicit there, not implicit.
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

/// Sync counters in from the C globals. C trusts `0 <= n <= MAX`;
/// clamping (as in slice 01 `imports_snapshot`) keeps a broken
/// invariant from becoming an out-of-bounds slice instead of merely
/// wrong diagnostics. DEVIATION (D1/TODO 1): `g_nlive_regions` is
/// trusted as maintained by these wrappers from process start.
fn registry_from_globals(slots: &'static mut [Region]) -> RegionRegistry<'static> {
    fn clamp_count(n: c_int) -> usize {
        if n > 0 {
            (n as usize).min(MAX_REGIONS)
        } else {
            0
        }
    }
    // SAFETY: caller holds `g_regions_lock` (see above); the reads and
    // the slice borrow stay inside that critical section.
    unsafe {
        let nslots = clamp_count(ptr::addr_of!(g_nregions).read());
        let nlive = clamp_count(ptr::addr_of!(g_nlive_regions).read()).min(nslots);
        RegionRegistry::with_counts(slots, nslots, nlive)
    }
}

/// Borrow the C table as a slice. SAFETY: caller holds the lock;
/// the slice is only used while the guard lives.
fn global_slots() -> &'static mut [Region] {
    // SAFETY: `g_regions` is a valid `[Region; MAX_REGIONS]` in C;
    // the lock (held by callers of this helper's result) excludes
    // concurrent Rust/C mutation for the borrow's use.
    unsafe { &mut *ptr::addr_of_mut!(g_regions) }
}

/// Write both counters back in the same critical section (§3.2 inv. 3).
fn sync_counters_to_globals(reg: &RegionRegistry) {
    // SAFETY: caller holds `g_regions_lock`.
    unsafe {
        ptr::addr_of_mut!(g_nregions).write(reg.nslots() as c_int);
        ptr::addr_of_mut!(g_nlive_regions).write(reg.nlive() as c_int);
    }
}

/// One §3.5 compaction trace line, gated on `TL_TRACE_IMPORTS=1`
/// (the C flag `g_trace_imports`), so gate R2 can prove the path fired.
/// Called with the lock held and after counters are synced, matching
/// C's print-under-lock trace sites.
fn trace_compaction(live: usize, reclaimed: usize) {
    if reclaimed == 0 {
        return;
    }
    // SAFETY: plain C bool read; a torn read is impossible for a byte
    // flag and any stale value only affects this diagnostic line.
    let trace = unsafe { ptr::addr_of!(g_trace_imports).read() };
    if trace {
        eprintln!(
            "tl-run: region registry compacted: live {live}, reclaimed {reclaimed} tombstones"
        );
    }
}

/// C `printf("%#llx", v)` rendering: `0x…` lowercase, but plain `0`
/// for zero (the `#` flag adds the prefix only for non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// The one loud-fatal helper (spec §3.4). Precondition: the caller has
/// already dropped `RegionsLockGuard` and synced counters, i.e. no lock
/// is held here — the C helper's first action is the same unlock.
/// DEVIATION (D2): text and both call sites replace C's add-only line.
fn region_registry_full(full: RegistryFull) -> ! {
    eprintln!(
        "tl-run: guest region registry full (cap {}, live {}, slots {}, tombstones {}) \
         op={} rejected [{},{})",
        full.cap,
        full.live,
        full.slots,
        full.tombstones(),
        full.op,
        c_hex(full.rejected_lo),
        c_hex(full.rejected_hi),
    );
    let _ = std::io::stderr().flush();
    let _ = std::io::stdout().flush();
    std::process::exit(EXIT_REGISTRY_FULL)
}

/// Port of `add_region` (memory.c:31-83) against the C tables.
/// Never returns with the region unrecorded (§3.3 step 5).
pub fn add_region(lo: u64, hi: u64) {
    let guard = RegionsLockGuard::lock();
    let mut reg = registry_from_globals(global_slots());
    match reg.add(lo, hi) {
        Ok(outcome) => {
            sync_counters_to_globals(&reg);
            trace_compaction(reg.nlive(), outcome.compacted_tombstones);
            drop(guard);
        }
        Err(full) => {
            // Compaction (if any) is semantically invisible and the
            // counters in `full` are post-compaction; sync anyway so
            // the table is consistent up to the exit.
            sync_counters_to_globals(&reg);
            drop(guard); // unlock before dying (§3.4)
            region_registry_full(full);
        }
    }
}

/// Port of `remove_region_range` (memory.c:85-123) against the C
/// tables. Host-first pairing is the caller's obligation (§3.5):
/// this must only be called after a successful host `munmap`.
pub fn remove_region_range(lo: u64, hi: u64) {
    let guard = RegionsLockGuard::lock();
    let mut reg = registry_from_globals(global_slots());
    match reg.remove_range(lo, hi) {
        Ok(outcome) => {
            sync_counters_to_globals(&reg);
            trace_compaction(reg.nlive(), outcome.compacted_tombstones);
            drop(guard);
        }
        Err(full) => {
            sync_counters_to_globals(&reg);
            drop(guard); // unlock before dying (§3.4)
            region_registry_full(full);
        }
    }
}

/// Port of `in_regions` (memory.c:125-145) against the C tables.
/// DEVIATION (D5): takes `g_regions_lock` (spec §3.7/RC5); the caller
/// must not already hold it — locked internal callers use
/// `RegionRegistry::contains` directly (TODO 4).
pub fn in_regions(addr: u64, size: u64) -> bool {
    let _guard = RegionsLockGuard::lock();
    let reg = registry_from_globals(global_slots());
    reg.contains(addr, size)
}

/// Locked counter snapshot for diagnostics (spec §3.2/G4: logs must
/// distinguish genuine live exhaustion from churn leak).
pub fn region_counts() -> RegionCounters {
    let _guard = RegionsLockGuard::lock();
    let reg = registry_from_globals(global_slots());
    reg.counters()
}

// ---------------------------------------------------------------------------
// Tests: core logic over tiny slice-backed registries (fixture caps).
// The exit-126 wrappers are not exercised here (they would kill the
// test process); gates R1-R6 run them at integration (spec §5).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn registry<'b, const N: usize>(slots: &'b mut [Region; N]) -> RegionRegistry<'b> {
        RegionRegistry::new(slots)
    }

    #[test]
    fn empty_add_and_remove_are_noops() {
        let mut backing = [Region::default(); 4];
        let mut r = registry(&mut backing);
        assert_eq!(r.add(0x1000, 0x1000).unwrap().kind, AddKind::Empty);
        assert_eq!(r.add(0x2000, 0x1000).unwrap().kind, AddKind::Empty);
        assert_eq!(r.counters(), RegionCounters { cap: 4, slots: 0, live: 0, tombstones: 0 });
        r.add(0x1000, 0x3000).unwrap();
        let out = r.remove_range(0x2000, 0x2000).unwrap(); // D6: no spurious split
        assert_eq!(out, RemoveOutcome::default());
        assert_eq!(r.occupied(), &[Region { lo: 0x1000, hi: 0x3000 }]);
        assert_eq!(r.nlive(), 1);
    }

    #[test]
    fn merge_before_cap_check_succeeds_at_cap() {
        // Gate R4 shape: full table, adjacent add merges, no fatal.
        let mut backing = [Region::default(); 2];
        let mut r = registry(&mut backing);
        r.add(0x1000, 0x2000).unwrap();
        r.add(0x3000, 0x4000).unwrap();
        assert_eq!(r.add(0x2000, 0x3000).unwrap().kind, AddKind::Merged);
        assert_eq!(r.occupied(), &[Region { lo: 0x1000, hi: 0x4000 }]);
        assert_eq!((r.nslots(), r.nlive(), r.tombstones()), (1, 1, 0));
    }

    #[test]
    fn add_full_all_live_is_op_add_with_counts() {
        // Gate R3 shape: error record, table untouched (§3.4 atomicity).
        let mut backing = [Region::default(); 2];
        let mut r = registry(&mut backing);
        r.add(0x1000, 0x2000).unwrap();
        r.add(0x3000, 0x4000).unwrap();
        let err = r.add(0x5000, 0x6000).unwrap_err();
        assert_eq!(err.op, REGISTRY_FULL_OP_ADD);
        assert_eq!((err.rejected_lo, err.rejected_hi), (0x5000, 0x6000));
        assert_eq!(err.counters(), RegionCounters { cap: 2, slots: 2, live: 2, tombstones: 0 });
        assert_eq!(r.nlive(), 2);
    }

    #[test]
    fn tombstone_reclaim_in_place_without_compaction() {
        // §3.3 step 2 churn case: re-mmap at a just-munmap'd VA.
        let mut backing = [Region::default(); 2];
        let mut r = registry(&mut backing);
        r.add(0x1000, 0x2000).unwrap();
        r.add(0x3000, 0x4000).unwrap();
        let out = r.remove_range(0x1000, 0x2000).unwrap();
        assert_eq!(out.tombstoned, 1);
        assert_eq!((r.nslots(), r.nlive(), r.tombstones()), (2, 1, 1));
        assert_eq!(r.occupied()[0], Region { lo: 0x1000, hi: 0x1000 });
        assert!(!r.contains(0x1000, 1), "tombstone never matches sz>=1");
        let add = r.add(0x1000, 0x1800).unwrap();
        assert_eq!(add.kind, AddKind::ReclaimedTombstone);
        assert_eq!(add.compacted_tombstones, 0);
        assert_eq!((r.nslots(), r.nlive(), r.tombstones()), (2, 2, 0));
        assert!(r.contains(0x1000, 1) && r.contains(0x17FF, 1));
        assert!(!r.contains(0x1800, 1));
    }

    #[test]
    fn churn_reuses_tombstones_at_tiny_cap() {
        // Gate R2 shape at cap 2: repeated create/destroy cannot leak
        // slots, because reclaim absorbs churn before compaction.
        let mut backing = [Region::default(); 2];
        let mut r = registry(&mut backing);
        for _ in 0..1000 {
            r.add(0x1000, 0x2000).unwrap();
            r.remove_range(0x1000, 0x2000).unwrap();
        }
        assert_eq!((r.nslots(), r.nlive(), r.tombstones()), (1, 0, 1));
    }

    #[test]
    fn at_cap_add_compacts_then_inserts() {
        // §3.3 step 3: distinct non-adjacent VA (no reclaim possible),
        // table at cap with a tombstone -> compact, then insert.
        let mut backing = [Region::default(); 3];
        let mut r = registry(&mut backing);
        r.add(0x1000, 0x2000).unwrap();
        r.add(0x3000, 0x4000).unwrap();
        r.add(0x5000, 0x6000).unwrap();
        r.remove_range(0x3000, 0x4000).unwrap();
        assert_eq!((r.nslots(), r.nlive()), (3, 2));
        let out = r.add(0x7000, 0x8000).unwrap();
        assert_eq!(out.kind, AddKind::Inserted);
        assert_eq!(out.compacted_tombstones, 1);
        assert_eq!(r.occupied(), &[
            Region { lo: 0x1000, hi: 0x2000 },
            Region { lo: 0x5000, hi: 0x6000 },
            Region { lo: 0x7000, hi: 0x8000 },
        ]);
        assert_eq!(r.tombstones(), 0);
    }

    #[test]
    fn split_at_cap_all_live_fails_before_mutating() {
        // Gate R3 twin / D3: C truncated silently here; spec dies loud.
        let mut backing = [Region::default(); 2];
        let mut r = registry(&mut backing);
        r.add(0x1000, 0x4000).unwrap();
        r.add(0x5000, 0x6000).unwrap();
        let err = r.remove_range(0x2000, 0x3000).unwrap_err();
        assert_eq!(err.op, REGISTRY_FULL_OP_SPLIT);
        assert_eq!((err.rejected_lo, err.rejected_hi), (0x1000, 0x4000));
        assert_eq!(err.counters(), RegionCounters { cap: 2, slots: 2, live: 2, tombstones: 0 });
        // Untouched — in particular not truncated to [0x1000, 0x2000).
        assert_eq!(r.occupied(), &[
            Region { lo: 0x1000, hi: 0x4000 },
            Region { lo: 0x5000, hi: 0x6000 },
        ]);
    }

    #[test]
    fn split_at_cap_with_tombstone_compacts_then_splits() {
        // §3.6 step 1: tombstones exist -> compact, then split.
        let mut backing = [Region::default(); 3];
        let mut r = registry(&mut backing);
        r.add(0x1000, 0x4000).unwrap();
        r.add(0x5000, 0x6000).unwrap();
        r.add(0x7000, 0x8000).unwrap();
        r.remove_range(0x7000, 0x8000).unwrap(); // tombstone, slots still 3
        let out = r.remove_range(0x2000, 0x3000).unwrap();
        assert!(out.split);
        assert_eq!(out.compacted_tombstones, 1);
        assert_eq!(r.occupied(), &[
            Region { lo: 0x1000, hi: 0x2000 },
            Region { lo: 0x3000, hi: 0x4000 },
            Region { lo: 0x5000, hi: 0x6000 },
        ]);
        assert_eq!((r.nslots(), r.nlive(), r.tombstones()), (3, 3, 0));
        assert!(r.contains(0x3000, 1) && !r.contains(0x2000, 1));
    }

    #[test]
    fn remove_survivors_and_multi_region_span() {
        let mut backing = [Region::default(); 4];
        let mut r = registry(&mut backing);
        r.add(0x1000, 0x2000).unwrap();
        r.add(0x3000, 0x4000).unwrap();
        r.add(0x5000, 0x6000).unwrap();
        // Left survivor on the first, full tombstone in the middle,
        // right survivor on the last — one call, counters per §3.5.
        let out = r.remove_range(0x1800, 0x5800).unwrap();
        assert_eq!(out.tombstoned, 1);
        assert_eq!(r.occupied(), &[
            Region { lo: 0x1000, hi: 0x1800 },
            Region { lo: 0x3000, hi: 0x3000 },
            Region { lo: 0x5800, hi: 0x6000 },
        ]);
        assert_eq!((r.nslots(), r.nlive(), r.tombstones()), (3, 2, 1));
        // Removing over the tombstone again must not double-count -live.
        r.remove_range(0x3000, 0x4000).unwrap();
        assert_eq!((r.nslots(), r.nlive()), (3, 2));
    }

    #[test]
    fn contains_preserves_c_overflow_and_zero_size_edges() {
        let mut backing = [Region::default(); 2];
        let mut r = registry(&mut backing);
        r.add(0x1000, 0x2000).unwrap();
        assert!(r.contains(0x1000, 0x1000));
        assert!(!r.contains(0x1000, 0x1001));
        assert!(!r.contains(0x0FFF, 1));
        assert!(!r.contains(0x2000, 1));
        // Wrapping end (a + sz overflows u64) is rejected, as in C.
        assert!(!r.contains(0x1000, u64::MAX));
        // Tombstone the region: sz>=1 never matches, sz==0 at its lo
        // still does — both edges preserved verbatim from C (§3.2).
        r.remove_range(0x1000, 0x2000).unwrap();
        assert!(!r.contains(0x1000, 1));
        assert!(r.contains(0x1000, 0));
    }

    #[test]
    fn c_hex_matches_printf_hash_llx() {
        assert_eq!(c_hex(0), "0");
        assert_eq!(c_hex(0x1000), "0x1000");
        assert_eq!(c_hex(0xDEAD_BEEF), "0xdeadbeef");
    }
}
