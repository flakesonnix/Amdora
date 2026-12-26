//! Slice 51 — guest memory region registry: sorted merge-insert,
//! range removal (trim / tombstone / split), binary-search lookup,
//! `MAX_REGIONS` cap with loud fatal.
//!
//! C sources ported:
//! - `src/memory.c:25-29` — registry storage declarations:
//!   `Region g_regions[MAX_REGIONS]`, `g_nregions`, `g_regions_lock`
//!   (replaced here by the Rust-owned `RegionRegistry`; see TODOs).
//! - `src/memory.c:31-83` — `add_region`: `hi <= lo` no-op, sorted
//!   insertion merging overlapping/adjacent regions (and collapsing
//!   following regions it now overlaps), cap checked *after* the merge
//!   path, loud fatal on genuine overflow (`exit(126)`, line 73) with
//!   the C diagnostic text from line 71.
//! - `src/memory.c:85-123` — `remove_region_range`: no-overlap skip,
//!   interior split (right fragment silently dropped when the table
//!   is at cap, line 107), left/right survivor trims, full-cover
//!   tombstone (`hi = lo`, slot retained, line 117).
//! - `src/memory.c:125-145` — `in_regions`: binary search for the
//!   last slot with `lo <= a`, wrapping `a + sz` overflow guard.
//! - `src/tl.h:45-53` — `MAX_REGIONS 65536`, `Region { lo, hi }`,
//!   the `g_regions` / `g_nregions` / `g_regions_lock` externs and the
//!   three function signatures mirrored by the `extern "C"` wrappers.
//!
//! Call-site context only (not ported): `add_region` from
//! `loader.c:273`, `main.c:135`, `hostcall.c:470,1403,1460,1811,2201`;
//! `remove_region_range` from the guest `munmap` handler
//! (`hostcall.c:1820`, host `munmap` first, registry second);
//! `in_regions` from `interp.c:75`, `hostcall.c` passim and
//! `strip_pac_impl` (`memory.c:181`, slice 54).
//!
//! C semantics preserved (do not "fix" these while integrating):
//! - `add_region` with `hi <= lo` returns before doing anything.
//! - Merge is attempted before the cap check, so an add that merges
//!   succeeds even on a full table; the following-region collapse
//!   uses the *updated* `hi`, so merging chains.
//! - On genuine overflow the table is left untouched, the lock is
//!   released, the exact C line
//!   `tl-run: guest region registry full (%d regions) at %#llx`
//!   (cap, rejected `lo`) is printed to stderr, and the process
//!   exits 126. `%#llx` renders 0 as `0`, other values as `0x…`.
//! - `remove_region_range` keeps tombstone slots (`lo == hi`) in
//!   sorted position; they still occupy cap slots. A split that
//!   needs a slot at cap keeps only the left fragment and loses the
//!   right one silently (no diagnostic, no second chance) — C:107.
//! - `remove_region_range` has *no* empty-range guard in C, and this
//!   port has none either: removing the empty range `[x, x)` splits
//!   a region straddling `x` exactly as C does. Real callers pass
//!   `munmap` lengths > 0, so this is unreachable in practice, but it
//!   is observable C behaviour and is preserved (see the test).
//! - Re-processing a tombstone with a covering removal is a table
//!   no-op in C (`hi = lo` assigned again); preserved by the literal
//!   branch structure, with no live/tombstone counter invented — C
//!   has no `g_nlive_regions` (that is slice 56's spec, not this one).
//! - `in_regions` checks only the binary-search candidate (last slot
//!   with `lo <= a`): true iff `a + sz` does not wrap and ends at or
//!   before that slot's `hi`. Hence `sz == 0` at a slot's `lo`
//!   (including a tombstone's) returns true, and `sz >= 1` at a
//!   tombstone never matches. Both edges preserved verbatim.
//!
//! Deviations forced by the Rust shape (each marked in code):
//! - Storage is a Rust `Mutex`-guarded `RegionRegistry` (a `Vec` of
//!   slots plus the logical cap) instead of C's fixed array +
//!   `g_nregions` + `pthread_mutex_t`. Occupied-slot count, ordering
//!   and cap behaviour are identical; the cap is a field defaulting
//!   to `MAX_REGIONS` so tests can build tiny-cap registries without
//!   a build-time override.
//! - `in_regions` takes the mutex. C reads the table unlocked (a
//!   data race the slice-56 spec also flags); here every operation
//!   goes through the one `Mutex`, so a caller must not call
//!   `in_regions` while already holding the registry lock — internal
//!   locked sections must use the guarded table's own `contains`
//!   directly, not `RegionRegistry::contains` (which locks again).
//! - A poisoned mutex is recovered (`into_inner`) instead of
//!   panicking: C's `pthread_mutex_t` has no poison concept and
//!   stays usable; the core operations never panic while holding
//!   the lock, so recovery only matters after foreign panics.
//! - The fatal path prints with `eprintln!` and flushes explicitly
//!   before `process::exit(126)` (Rust exit runs no destructors and
//!   flushes nothing), after the lock guard has been dropped — the
//!   same unlock-print-exit ordering as C.
//!
//! Integration TODOs:
//! 1. Cut over atomically: delete `g_regions` / `g_nregions` /
//!     `g_regions_lock` definitions (`memory.c:27-29`) and the
//!     `tl.h:47-49` externs, and link this slice's `add_region` /
//!     `remove_region_range` / `in_regions` C-ABI wrappers in their
//!     place. Do not run C and Rust versions against different
//!     tables in between.
//! 2. Migrate the one direct-table reader, the guest `mmap`
//!     `MAP_FIXED` containment scan (`hostcall.c:1799-1807`), which
//!     locks `g_regions_lock` itself and reads `g_regions[]` raw:
//!     replace it with `RegionRegistry::snapshot()` (copy under the
//!     lock, scan unlocked) — it cannot lock a Rust `Mutex` via
//!     `g_regions_lock` once the pthread mutex is gone.
//! 3. Deadlock audit for the now-locking `in_regions`: verify no
//!     caller holds the registry lock across it. In C today that is
//!     only the `hostcall.c:1799` scan (TODO 2); everything else
//!     calls `in_regions` unlocked. Locked internal callers must use
//!     the table's `contains` directly.
//! 4. Fixture caps: production cap is the fixed `MAX_REGIONS` const
//!     (no runtime env knob, as in C); `RegionRegistry::with_capacity`
//!     exists for tests/integration fixtures that need tiny caps.
//! 5. Not ported: `rd_mem` / `wr_mem` / fault handler /
//!     `strip_pac_impl` in the rest of `memory.c`. They call
//!     `in_regions` above; note `rd_mem`/`wr_mem`'s callers may sit
//!     inside a locked section in future slices — see TODO 3.
//! 6. Slice 56 follow-ons deliberately out of scope here: live-count
//!     bookkeeping, tombstone reclaim/compaction, loud `op=split`
//!     failure (this slice keeps C's silent at-cap truncation).

use std::io::Write as _;
use std::sync::{Mutex, MutexGuard};

// ---------------------------------------------------------------------------
// Constants and the region entry (tl.h:45-46)
// ---------------------------------------------------------------------------

/// `tl.h:45` `#define MAX_REGIONS 65536` — fixed cap on occupied slots,
/// tombstones included. No runtime override, matching C.
pub const MAX_REGIONS: usize = 65_536;

/// Registry exhaustion exit code (`memory.c:73` `exit(126)`).
pub const EXIT_REGISTRY_FULL: i32 = 126;

/// `tl.h:46` `typedef struct { uint64_t lo, hi; } Region;` — a half-open
/// guest interval `[lo, hi)`. A tombstone left by `remove_region_range`
/// is the empty interval `lo == hi` retained at its former `lo`.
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

// ---------------------------------------------------------------------------
// Outcomes of the core operations (diagnostics only; table state is the
// source of truth, exactly as in C)
// ---------------------------------------------------------------------------

/// What `add` did to the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddKind {
    /// `hi <= lo`: C returns before locking or touching anything.
    Empty,
    /// Merged into the candidate slot at the insertion point
    /// (overlap or adjacency), possibly collapsing following slots.
    /// This path never checks the cap, as in C.
    Merged,
    /// Fresh slot inserted at the sorted position (cap-checked).
    Inserted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddOutcome {
    pub kind: AddKind,
    /// Following regions absorbed by the merge collapse (0 unless
    /// `kind == AddKind::Merged` and the widened `hi` reached them).
    pub collapsed: usize,
}

/// Occupied slots at `capacity` and a non-mergeable add arrived
/// (`memory.c:67-75`). Carries exactly what the C diagnostic prints:
/// the cap and the rejected `lo`. The table is untouched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegistryFull {
    pub cap: usize,
    pub rejected_lo: u64,
}

// ---------------------------------------------------------------------------
// Unlocked core table — every method assumes the caller holds the lock
// (via `RegionRegistry`) or has `&mut` access in a test.
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RegionTable {
    /// Occupied slots in sorted order, tombstones included:
    /// `regions.len()` is C's `g_nregions`.
    regions: Vec<Region>,
    /// Logical cap on occupied slots (`MAX_REGIONS` in production).
    capacity: usize,
}

impl RegionTable {
    fn new(capacity: usize) -> Self {
        Self {
            regions: Vec::new(),
            capacity,
        }
    }

    /// Port of `add_region` (`memory.c:31-83`), minus locking and the
    /// fatal exit (returned as `Err(..)` for the wrapper to report).
    fn add(&mut self, lo: u64, hi: u64) -> Result<AddOutcome, RegistryFull> {
        if hi <= lo {
            return Ok(AddOutcome {
                kind: AddKind::Empty,
                collapsed: 0,
            });
        }

        // Find insertion point: first slot not entirely before `lo`
        // (`memory.c:41` `while (i < g_nregions && g_regions[i].hi < lo) i++`).
        let mut i = 0usize;
        while i < self.regions.len() && self.regions[i].hi < lo {
            i += 1;
        }

        if i < self.regions.len() && self.regions[i].lo <= hi {
            // Overlap or adjacency with slot i. `<=` on both sides is
            // C's test at :43/:51 — a region ending exactly where `lo`
            // begins (slot i's `hi == lo`, so the scan stopped there)
            // or beginning exactly where `hi` ends merges too.
            if lo < self.regions[i].lo {
                self.regions[i].lo = lo;
            }
            if hi > self.regions[i].hi {
                self.regions[i].hi = hi;
            }
            let mut collapsed = 0usize;
            while i + 1 < self.regions.len() && self.regions[i + 1].lo <= self.regions[i].hi {
                if self.regions[i + 1].hi > self.regions[i].hi {
                    self.regions[i].hi = self.regions[i + 1].hi;
                }
                // C `memmove`s the tail down over slot i+1 (:55) and
                // decrements `g_nregions`; `Vec::remove` is the same shift.
                self.regions.remove(i + 1);
                collapsed += 1;
            }
            self.debug_assert_invariants();
            return Ok(AddOutcome {
                kind: AddKind::Merged,
                collapsed,
            });
        }

        if self.regions.len() >= self.capacity {
            return Err(RegistryFull {
                cap: self.capacity,
                rejected_lo: lo,
            });
        }

        // Sorted insert: C `memmove`s slots `i..` one up (:77).
        self.regions.insert(i, Region { lo, hi });
        self.debug_assert_invariants();
        Ok(AddOutcome {
            kind: AddKind::Inserted,
            collapsed: 0,
        })
    }

    /// Port of `remove_region_range` (`memory.c:85-123`), minus
    /// locking. Literal branch-for-branch transcription, including
    /// the missing empty-range guard and the silent at-cap split
    /// truncation — see the module docs.
    fn remove_range(&mut self, lo: u64, hi: u64) {
        let mut i = 0usize;
        while i < self.regions.len() {
            let region = self.regions[i];
            if region.hi <= lo || region.lo >= hi {
                i += 1;
                continue;
            }

            if region.lo < lo && region.hi > hi {
                // Split: the removal range lies strictly inside this
                // region, which is therefore the only affected slot.
                if self.regions.len() < self.capacity {
                    // C shifts the tail up, writes the right fragment
                    // at i+1 from the *old* `hi`, then truncates i
                    // (`memory.c:99-103`). `Vec::insert` is the shift;
                    // `region.hi` is the pre-truncation value.
                    self.regions.insert(
                        i + 1,
                        Region {
                            lo: hi,
                            hi: region.hi,
                        },
                    );
                    self.regions[i].hi = lo;
                } else {
                    // At cap C keeps only the left fragment and loses
                    // the right one without a word (`memory.c:107`).
                    self.regions[i].hi = lo;
                }
                break;
            }

            if region.lo < lo {
                // Left survivor: keep [region.lo, lo).
                self.regions[i].hi = lo;
            } else if region.hi > hi {
                // Right survivor: keep [hi, region.hi).
                self.regions[i].lo = hi;
            } else {
                // Full cover: tombstone. The slot stays (cap slot is
                // not freed) and `lo` is kept so ordering is stable.
                // Re-removing over an existing tombstone lands here
                // too and rewrites the same value, as in C.
                self.regions[i].hi = self.regions[i].lo;
            }
            i += 1;
        }
        self.debug_assert_invariants();
    }

    /// Port of the `in_regions` search (`memory.c:125-145`), without
    /// locking: binary search for the last slot with `lo <= addr`,
    /// then the wrapping-end containment test against that slot only.
    fn contains(&self, addr: u64, size: u64) -> bool {
        // `isize` mirrors C's signed `lo_i`/`hi_i`/`cand = -1` indices.
        let mut lo_i: isize = 0;
        let mut hi_i: isize = self.regions.len() as isize - 1;
        let mut cand: Option<usize> = None;
        while lo_i <= hi_i {
            let mid = lo_i + (hi_i - lo_i) / 2;
            let mid = mid as usize;
            if self.regions[mid].lo <= addr {
                cand = Some(mid);
                lo_i = mid as isize + 1;
            } else {
                hi_i = mid as isize - 1;
            }
        }

        let Some(cand) = cand else {
            return false;
        };
        // `end >= addr` rejects the `addr + size` wrap, exactly as C.
        let end = addr.wrapping_add(size);
        end >= addr && end <= self.regions[cand].hi
    }

    fn debug_assert_invariants(&self) {
        debug_assert!(
            self.regions.len() <= self.capacity,
            "occupied slots within cap"
        );
        for window in self.regions.windows(2) {
            debug_assert!(window[0].lo <= window[1].lo, "slots sorted by lo");
        }
        for slot in &self.regions {
            debug_assert!(slot.lo <= slot.hi, "slot lo <= hi (live or tombstone)");
        }
    }
}

// ---------------------------------------------------------------------------
// Mutex-guarded registry — the public, locked face of the table.
// `add` / `remove_range` / `contains` lock per call, like C's
// `pthread_mutex_lock(&g_regions_lock)` pairs.
// ---------------------------------------------------------------------------

/// Guest region registry guarded by a `Mutex` (`memory.c:29`
/// `g_regions_lock`). Occupied slots are kept sorted by `lo`,
/// tombstones included, at most `capacity` of them.
#[derive(Debug)]
pub struct RegionRegistry {
    inner: Mutex<RegionTable>,
}

impl RegionRegistry {
    /// Empty registry at the production cap (`MAX_REGIONS`, `tl.h:45`).
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(RegionTable {
                regions: Vec::new(),
                capacity: MAX_REGIONS,
            }),
        }
    }

    /// Empty registry with a fixture cap (tests / integration rigs).
    /// Production uses `new()`; the cap is still fixed for the life
    /// of the registry, as C's compile-time macro is.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(RegionTable::new(capacity)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RegionTable> {
        // Recover from poisoning instead of propagating a panic: the
        // C mutex has no poison state, and the table operations above
        // do not panic while holding the lock (a failed allocation
        // aborts the process rather than unwinding through here).
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Slot cap (`MAX_REGIONS` unless built with `with_capacity`).
    pub fn capacity(&self) -> usize {
        self.lock().capacity
    }

    /// Occupied slots, tombstones included (`g_nregions`).
    pub fn len(&self) -> usize {
        self.lock().regions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copy of the occupied slots in sorted order, tombstones
    /// included, taken under the lock. For bulk scans (e.g. the
    /// `MAP_FIXED` containment check, TODO 2) callers scan the copy
    /// instead of holding the lock across the scan.
    pub fn snapshot(&self) -> Vec<Region> {
        self.lock().regions.clone()
    }

    /// Locked `add_region` core: `Ok` reports the merge/insert, and
    /// `Err(RegistryFull)` (table untouched) is the condition under
    /// which the C wrapper dies loud with exit 126.
    pub fn add(&self, lo: u64, hi: u64) -> Result<AddOutcome, RegistryFull> {
        // C returns on `hi <= lo` before taking the lock (`memory.c:33`
        // precedes :35); keep that ordering here too.
        if hi <= lo {
            return Ok(AddOutcome {
                kind: AddKind::Empty,
                collapsed: 0,
            });
        }
        self.lock().add(lo, hi)
    }

    /// Locked `remove_region_range`: tombstones, trims, splits, and
    /// silently truncates an at-cap split, exactly as C.
    pub fn remove_range(&self, lo: u64, hi: u64) {
        self.lock().remove_range(lo, hi);
    }

    /// Locked `in_regions` search, for callers holding no lock;
    /// locked internal sections use the guarded table's `contains`
    /// directly instead (see module docs / TODO 3).
    pub fn contains(&self, addr: u64, size: u64) -> bool {
        self.lock().contains(addr, size)
    }
}

impl Default for RegionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// The process-wide registry (`g_regions` / `g_nregions` /
/// `g_regions_lock`, `memory.c:27-29`) for the C-ABI wrappers below.
static GLOBAL_REGISTRY: RegionRegistry = RegionRegistry::new();

// ---------------------------------------------------------------------------
// Loud fatal on cap exhaustion (memory.c:67-75)
// ---------------------------------------------------------------------------

/// C `printf("%#llx", v)` rendering: `0x…` lowercase, but plain `0`
/// for zero (the `#` flag adds the prefix only for non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// The `memory.c:71-73` fatal, verbatim text and exit code.
/// Precondition: no registry lock is held (the lock guard inside
/// `RegionRegistry::add` has already dropped by the time the wrapper
/// calls this, mirroring C's unlock-before-print).
fn region_registry_full(full: RegistryFull) -> ! {
    eprintln!(
        "tl-run: guest region registry full ({} regions) at {}",
        full.cap,
        c_hex(full.rejected_lo)
    );
    let _ = std::io::stderr().flush();
    let _ = std::io::stdout().flush();
    std::process::exit(EXIT_REGISTRY_FULL)
}

// ---------------------------------------------------------------------------
// C-ABI wrappers (tl.h:51-53) — the names C callers link against.
// ---------------------------------------------------------------------------

/// Port of `add_region` (`memory.c:31-83`). On cap exhaustion the
/// lock has already been released inside `RegionRegistry::add`;
/// this wrapper then prints C's line and exits 126.
#[no_mangle]
pub extern "C" fn add_region(lo: u64, hi: u64) {
    if let Err(full) = GLOBAL_REGISTRY.add(lo, hi) {
        region_registry_full(full);
    }
}

/// Port of `remove_region_range` (`memory.c:85-123`). Host-first
/// pairing is the caller's obligation: only call after a successful
/// host `munmap` (as at `hostcall.c:1820`).
#[no_mangle]
pub extern "C" fn remove_region_range(lo: u64, hi: u64) {
    GLOBAL_REGISTRY.remove_range(lo, hi);
}

/// Port of `in_regions` (`memory.c:125-145`). DEVIATION from C: the
/// search runs under the registry lock (C searched unlocked), so
/// callers must not already hold it — see the module docs.
#[no_mangle]
pub extern "C" fn in_regions(addr: u64, size: u64) -> bool {
    GLOBAL_REGISTRY.contains(addr, size)
}

// ---------------------------------------------------------------------------
// Tests — the unlocked/`&self` core over tiny-cap registries. The
// exit-126 wrapper itself is not exercised (it would kill the test
// process); its trigger condition is pinned via `RegistryFull`.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn r(lo: u64, hi: u64) -> Region {
        Region { lo, hi }
    }

    #[test]
    fn empty_or_reversed_add_is_noop() {
        let reg = RegionRegistry::with_capacity(4);
        assert_eq!(reg.add(0x1000, 0x1000).unwrap().kind, AddKind::Empty);
        assert_eq!(reg.add(0x2000, 0x1000).unwrap().kind, AddKind::Empty);
        assert!(reg.is_empty());
        assert_eq!(reg.snapshot(), vec![]);
    }

    #[test]
    fn inserts_are_kept_sorted() {
        let reg = RegionRegistry::with_capacity(8);
        reg.add(0x5000, 0x6000).unwrap();
        reg.add(0x1000, 0x2000).unwrap();
        reg.add(0x3000, 0x4000).unwrap();
        assert_eq!(
            reg.snapshot(),
            vec![r(0x1000, 0x2000), r(0x3000, 0x4000), r(0x5000, 0x6000)]
        );
        assert_eq!(reg.len(), 3);
        assert_eq!(reg.capacity(), 8);
    }

    #[test]
    fn overlap_and_adjacency_merge_and_collapse_chain() {
        let reg = RegionRegistry::with_capacity(8);
        reg.add(0x1000, 0x2000).unwrap();
        reg.add(0x3000, 0x4000).unwrap();
        reg.add(0x5000, 0x6000).unwrap();
        // Adjacent on both sides: bridges the first two regions.
        let out = reg.add(0x2000, 0x3000).unwrap();
        assert_eq!((out.kind, out.collapsed), (AddKind::Merged, 1));
        assert_eq!(reg.snapshot(), vec![r(0x1000, 0x4000), r(0x5000, 0x6000)]);
        // Overlapping add grows the left edge…
        let out = reg.add(0x0800, 0x1800).unwrap();
        assert_eq!((out.kind, out.collapsed), (AddKind::Merged, 0));
        // …and an add covering everything collapses the rest via the
        // widened-hi chain.
        let out = reg.add(0x0000, 0x7000).unwrap();
        assert_eq!((out.kind, out.collapsed), (AddKind::Merged, 1));
        assert_eq!(reg.snapshot(), vec![r(0x0000, 0x7000)]);
    }

    #[test]
    fn merge_succeeds_at_cap_before_cap_check() {
        let reg = RegionRegistry::with_capacity(2);
        reg.add(0x1000, 0x2000).unwrap();
        reg.add(0x3000, 0x4000).unwrap();
        // Table full, but the bridging add merges: no RegistryFull.
        let out = reg.add(0x2000, 0x3000).unwrap();
        assert_eq!(out.kind, AddKind::Merged);
        assert_eq!(reg.snapshot(), vec![r(0x1000, 0x4000)]);
    }

    #[test]
    fn add_at_cap_all_disjoint_fails_without_mutating() {
        let reg = RegionRegistry::with_capacity(2);
        reg.add(0x1000, 0x2000).unwrap();
        reg.add(0x3000, 0x4000).unwrap();
        let err = reg.add(0x5000, 0x6000).unwrap_err();
        assert_eq!(
            err,
            RegistryFull {
                cap: 2,
                rejected_lo: 0x5000
            }
        );
        assert_eq!(reg.snapshot(), vec![r(0x1000, 0x2000), r(0x3000, 0x4000)]);
    }

    #[test]
    fn remove_trims_left_and_right_survivors() {
        let reg = RegionRegistry::with_capacity(4);
        reg.add(0x1000, 0x4000).unwrap();
        reg.remove_range(0x1000, 0x2000); // right survivor keeps [0x2000, 0x4000)
        assert_eq!(reg.snapshot(), vec![r(0x2000, 0x4000)]);
        reg.remove_range(0x3000, 0x4000); // left survivor keeps [0x2000, 0x3000)
        assert_eq!(reg.snapshot(), vec![r(0x2000, 0x3000)]);
        assert_eq!(reg.len(), 1, "trims never change the slot count");
    }

    #[test]
    fn remove_full_cover_leaves_tombstone_slot() {
        let reg = RegionRegistry::with_capacity(4);
        reg.add(0x1000, 0x2000).unwrap();
        reg.add(0x3000, 0x4000).unwrap();
        reg.remove_range(0x3000, 0x4000);
        assert_eq!(reg.snapshot(), vec![r(0x1000, 0x2000), r(0x3000, 0x3000)]);
        assert!(reg.snapshot()[1].is_tombstone() && !reg.snapshot()[1].is_live());
        // Re-removing over the tombstone is a no-op in C; the slot stays.
        reg.remove_range(0x3000, 0x4000);
        assert_eq!(reg.len(), 2);
        // A fresh add exactly over the tombstone merges into it, as
        // C's candidate test (`lo <= hi` at the tombstone) dictates.
        let out = reg.add(0x3000, 0x3800).unwrap();
        assert_eq!(out.kind, AddKind::Merged);
        assert_eq!(reg.snapshot(), vec![r(0x1000, 0x2000), r(0x3000, 0x3800)]);
    }

    #[test]
    fn remove_spanning_many_regions_trims_tombstones_and_trims() {
        let reg = RegionRegistry::with_capacity(8);
        reg.add(0x1000, 0x2000).unwrap();
        reg.add(0x3000, 0x4000).unwrap();
        reg.add(0x5000, 0x6000).unwrap();
        reg.remove_range(0x1800, 0x5800);
        assert_eq!(
            reg.snapshot(),
            vec![r(0x1000, 0x1800), r(0x3000, 0x3000), r(0x5800, 0x6000)]
        );
    }

    #[test]
    fn remove_interior_hole_splits_region() {
        let reg = RegionRegistry::with_capacity(4);
        reg.add(0x1000, 0x4000).unwrap();
        reg.remove_range(0x2000, 0x3000);
        assert_eq!(reg.snapshot(), vec![r(0x1000, 0x2000), r(0x3000, 0x4000)]);
        assert!(reg.contains(0x1000, 1) && reg.contains(0x3000, 1));
        assert!(!reg.contains(0x2000, 1) && !reg.contains(0x2FFF, 1));
    }

    #[test]
    fn remove_interior_hole_at_cap_silently_truncates_right_fragment() {
        // C `memory.c:107`: no slot free, so only `[lo, hole_lo)` is
        // kept and `[hole_hi, hi)` is lost with no diagnostic.
        let reg = RegionRegistry::with_capacity(2);
        reg.add(0x1000, 0x4000).unwrap();
        reg.add(0x5000, 0x6000).unwrap();
        reg.remove_range(0x2000, 0x3000);
        assert_eq!(reg.snapshot(), vec![r(0x1000, 0x2000), r(0x5000, 0x6000)]);
        assert!(!reg.contains(0x3000, 1), "right fragment was dropped, as in C");
    }

    #[test]
    fn empty_remove_range_splits_straddling_region_as_in_c() {
        // Preserved quirk: C has no `hi <= lo` guard in
        // `remove_region_range`, so `[x, x)` strictly inside a region
        // takes the split branch. Callers never pass empty ranges.
        let reg = RegionRegistry::with_capacity(4);
        reg.add(0x1000, 0x4000).unwrap();
        reg.remove_range(0x2000, 0x2000);
        assert_eq!(reg.snapshot(), vec![r(0x1000, 0x2000), r(0x2000, 0x4000)]);
    }

    #[test]
    fn contains_binary_search_boundaries() {
        let reg = RegionRegistry::with_capacity(8);
        assert!(!reg.contains(0x1000, 1), "empty registry");
        reg.add(0x1000, 0x2000).unwrap();
        reg.add(0x3000, 0x4000).unwrap();
        reg.add(0x5000, 0x6000).unwrap();
        assert!(!reg.contains(0x0FFF, 1), "before first region");
        assert!(reg.contains(0x1000, 1), "at first lo");
        assert!(reg.contains(0x1FFF, 1), "last byte of first region");
        assert!(!reg.contains(0x2000, 1), "at first hi (exclusive)");
        assert!(!reg.contains(0x2500, 1), "in the gap: candidate is region 1");
        assert!(reg.contains(0x3000, 0x1000), "exactly the second region");
        assert!(!reg.contains(0x3000, 0x1001), "one byte past the candidate hi");
        assert!(reg.contains(0x5FFF, 1), "last region via binary search");
        assert!(!reg.contains(0x6000, 1), "at last hi (exclusive)");
    }

    #[test]
    fn contains_preserves_c_overflow_and_zero_size_edges() {
        let reg = RegionRegistry::with_capacity(4);
        reg.add(0x1000, 0x2000).unwrap();
        // Wrapping end is rejected by the `end >= addr` test, as in C.
        assert!(!reg.contains(0x1000, u64::MAX));
        assert!(!reg.contains(0x1000, u64::MAX - 0xFFF));
        // sz == 0 at a region lo matches (end == addr <= hi).
        assert!(reg.contains(0x1000, 0));
        // sz==0 at hi also matches in C (end == addr == hi <= hi).
        assert!(reg.contains(0x2000, 0));
        assert!(!reg.contains(0x0FFF, 0), "before the candidate's lo: no candidate");
    }

    #[test]
    fn contains_tombstone_candidate_edges() {
        let reg = RegionRegistry::with_capacity(4);
        reg.add(0x1000, 0x2000).unwrap();
        reg.add(0x3000, 0x4000).unwrap();
        reg.remove_range(0x3000, 0x4000); // tombstone [0x3000, 0x3000)
        assert!(!reg.contains(0x3000, 1), "sz>=1 never matches a tombstone");
        // …while sz==0 at the tombstone lo still matches, verbatim C:
        // candidate hi is 0x3000 and end == 0x3000 <= 0x3000.
        assert!(reg.contains(0x3000, 0));
        // The binary search candidate for a gap address below the
        // tombstone is the first region, whose hi bounds the test.
        assert!(!reg.contains(0x2500, 1));
        assert!(reg.contains(0x1000, 0x1000));
    }

    #[test]
    fn disjoint_adds_from_many_threads_stay_sorted_and_complete() {
        // Exercises the Mutex guard proper: concurrent locked adds.
        let reg = Arc::new(RegionRegistry::with_capacity(64));
        let mut handles = Vec::new();
        for t in 0..4u64 {
            let reg = Arc::clone(&reg);
            handles.push(std::thread::spawn(move || {
                for k in 0..16u64 {
                    let lo = 0x10_0000 + (t * 16 + k) * 0x2000;
                    reg.add(lo, lo + 0x1000).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let snap = reg.snapshot();
        assert_eq!(snap.len(), 64);
        assert!(snap.windows(2).all(|w| w[0].lo < w[1].lo && w[0].hi <= w[1].lo));
        for region in &snap {
            assert!(reg.contains(region.lo, 1));
        }
    }

    #[test]
    fn c_hex_matches_printf_hash_llx() {
        assert_eq!(c_hex(0), "0");
        assert_eq!(c_hex(0x1000), "0x1000");
        assert_eq!(c_hex(0xDEAD_BEEF), "0xdeadbeef");
    }

    #[test]
    fn production_registry_uses_max_regions_cap() {
        assert_eq!(RegionRegistry::new().capacity(), MAX_REGIONS);
        assert_eq!(MAX_REGIONS, 65_536);
        assert_eq!(EXIT_REGISTRY_FULL, 126);
    }
}
