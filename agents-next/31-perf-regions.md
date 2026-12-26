# 31 — Perf spec: sorted region intervals, binary-search `in_regions`, merge-on-`add_region`, tombstone-on-`munmap`

| | |
|---|---|
| Agent | 31/50 — region-registry performance spec |
| Owns | One replacement: the guest-region registry scan used by every fetch and memory access — sorted intervals + binary search in `in_regions`, binary-search insertion/merge in `add_region`, tombstones in `remove_region_range`/`munmap`, plus the lock/cache protocol that makes the fast path race-free. Design, semantics contract, and acceptance tests only — no code in this doc. |
| Parent plan | `agents-node/20-integration-plan.md` §3-M5 item 2 (`:261-263`): "`in_regions`→O(1)-ish: cached last region + sorted intervals; today it is a linear scan per instruction and per memory access", acceptance at M5 end (`:274-275`: MIPS table before/after, M3/M4 outputs byte-identical) |
| Registry design | `agents-node/07-v8-jit-mmap.md` §5.1 Registry v2 (`:378-426`: sorted, non-overlapping, split/merge at every boundary, coalescing, `g_regions_lock`, remove-before-host-`munmap`) and §5.2 handlers (`:428-532`). This spec is the search/insertion mechanics half of that registry; the `guest_prot`/`kind` columns and their enforcement stay in 07 (see §5). |
| Baseline note | `20`/`07` were written against `cb7819c` (256-entry append-only registry). The working tree at writing already carries uncommitted M5 work: `MAX_REGIONS` 65536, a binary-search `in_regions`, merge-on-add, and tombstoning remove (`src/tl.c:59-125`), but with the defects listed in §1. All `tl.c` line numbers below are that working tree — re-grep before implementing; the region block is an active conflict zone (cf. `agents-next/30` §7-R5). |
| Out of scope | The `guest_prot`/`kind` columns and fetch/load/store enforcement (07 §5.1–5.3), host-`mprotect` materialisation of `PROT_NONE` reservations (07 §5.2), M5.1 `sigsetjmp` fast path, the import/guest-symbol hashes (`agents-next/30`), block-cache invalidation (`agents-next/33`, `g_store_gen` at `tl.c:133` is a separate counter), growing the static cap |

**Decision in one paragraph:** keep the flat static array `g_regions[]` sorted by
`lo`, and make every operation binary-searched: `in_regions` finds the candidate
interval (greatest `lo ≤ a`) in O(log n) and, on the hot path, usually O(1) via a
per-thread last-region cache validated against an atomic generation counter;
`add_region` lower-bounds its insertion point, then absorbs every overlapping or
touching live interval — and every tombstone inside the result — into one merged
interval with a single `memmove` deletion; `munmap`'s `remove_region_range`
starts at the lower bound of the first overlapped interval and turns fully
covered intervals into tombstones (`hi = lo`, slot retained), trims partial
overlaps, and splits straddlers. Tombstones are compacted lazily (capacity
pressure or churn ratio), never on the lookup path. No new data structure, no
signature changes: all existing `add_region` callers (loader segments
`tl.c:576`, guest stacks `:2296/:2672`, `mmap` `:1068`, TLS TCBs per
`agents-next/06`) keep working unchanged.

---

## 1. What exists today (verified in source)

| Fact | Evidence (working tree) |
|---|---|
| Registry: static array, `lo`/`hi` only, cap 65536 (~1 MiB BSS), existing mutex | `tl.c:60-63`. No `guest_prot`/`kind` columns yet (07 §5.1 v2 is future work, §5 below) |
| `add_region` merges, but finds the spot with a linear scan and inserts with `memmove` | `tl.c:64-90`: `while(g_regions[i].hi<lo) i++`, forward-merge loop deleting one slot per `memmove`, loud `exit(126)` only on the non-merging full path (`:82-85`). Correct shape, O(n) search; the scan restarts from 0 for every segment/`mmap` |
| `remove_region_range` tombstones, but scans the whole table and silently truncates at capacity | `tl.c:91-110`: full linear scan; split inserts a right survivor, but at `MAX_REGIONS` drops it (`:102` `else { g_regions[i].hi=lo; }`) — the right survivor silently stops resolving, so fetch there falls to exit 126 although the guest mapping is valid. This is the one outright correctness defect in the block |
| `in_regions` binary-searches — but **unlocked** | `tl.c:111-121` reads `g_regions[]`/`g_nregions` with no lock while `add_region`/`remove_region_range` mutate the same array under `g_regions_lock` (memmoves included). A concurrent guest thread's `mmap`/`munmap` gives torn reads: stale `g_nregions`, half-moved entries. UB, and the race 07 §5.1 (`:418-426`) already flagged |
| Whole-range containment is the current semantics | `in_regions(a,sz)` (`:118-120`): candidate interval must contain all of `[a,a+sz)`, with an overflow check `end>=a`. Accesses straddling two live intervals return false (see S1) |
| `munmap` unmaps on the host **before** deregistering | `tl.c:1075-1079`: host `munmap` first, then `remove_region_range`. Window between the two where `in_regions` claims a range the host has unmapped; a racing fetch then faults in `memcpy` (139 roulette) instead of failing the registry check cleanly. 07 §5.1 (`:423-426`) prescribes the opposite order |
| `mmap(MAP_FIXED)` containment re-implements a linear scan | `tl.c:1053-1066`: locks, scans for overlap/containment by hand. Same question `in_regions` answers; should reuse the locked helper (§4) |
| Callers are per-instruction / per-access | Loop-head fetch check `run_interp` (`tl.c:1228`), `rd_mem`/`wr_mem` (`:129/:136`), `mem_ok` (`:125`, `CHECK_MEM` `:126`), `strip_pac` (`:288`, itself called from every host-call return), import guard (`:253`), stack-arg validity (`:1179/:1200`). Lookup cost multiplies by instructions executed — this is why M5.2 exists |
| No live/tombstone accounting, no compaction | Tombstones (`hi=lo`, `:107`) are never reclaimed. Under V8/worker/TLS churn (`agents-next/42` W5 churn, `agents-next/06` TCB alloc/free) the table can fill with empty slots alone, then trip the loud-full exit on a perfectly ordinary `mmap` |

Cost shape today: fetch/memory checks are O(log n) scattered loads with a data
race; insert/remove are O(n). At Node scale (thousands of V8 `MAP_FIXED` commits
inside one reservation, per 07 §4) the insert scan and the race, not the binary
search, are the remaining M5.2 debt.

## 2. Semantics contract (must be preserved)

- **S1 — Single-interval containment.** `in_regions(a,sz)` is true iff some
  **live** interval `[lo,hi)` satisfies `lo ≤ a` and `a+sz ≤ hi`, with `sz > 0`
  and no `a+sz` overflow (overflow → false, as today `:119-120`; `sz==0` →
  false, a deliberate tightening — no caller passes 0, and today's
  `end<=hi` at `a==hi` returning true for an empty range is meaningless).
  An access straddling two live intervals is false even if both sides are
  mapped. Inherited unchanged: with merge-on-add (S3) adjacent live intervals
  do not exist in the current no-prot table, so straddles can only occur across
  a genuine gap. The registry-v2 caveat (prot-split adjacency) is §5/R7.
- **S2 — Half-open, sorted, disjoint.** Intervals are `[lo,hi)`, `lo ≤ hi`;
  the array is sorted by `lo`; live intervals never overlap. See invariants
  I1–I8 (§3).
- **S3 — Maximality after `add_region`.** When `add_region(lo,hi)` returns, no
  two live intervals overlap or touch (touch = `prev.hi == next.lo`): the new
  range has absorbed every live interval it overlaps or touches, on both sides.
  This is what licenses S1's single-interval check.
- **S4 — Tombstones are invisible.** An empty interval (`lo==hi`) contains
  nothing, for any `sz>0`; it exists only to keep the array sorted and delay
  the `memmove` a physical deletion would cost. Re-adding a range over a
  tombstone resurrects/absorbs it (§3.3) — a `munmap` followed by `mmap` at the
  same VA must resolve exactly as a fresh mapping.
- **S5 — `munmap` survivors are exact.** After `remove_region_range(lo,hi)`
  (or the guest `munmap` handler returning 0): no part of `[lo,hi)` resolves;
  a left-partial survivor is `[old_lo,lo)`, right-partial `[hi,old_hi)`, and a
  straddled interval survives as both, bit-for-bit.
- **S6 — Capacity failure is loud, never silent.** If a needed slot cannot be
  had even after compaction, print `lo/hi` + live/tombstone counts and
  `exit(126)` — the existing `add_region` full behaviour (`tl.c:82-85`),
  extended to the split path that today truncates silently (`:102`). A guest
  `munmap`/`mmap` must never be answered with a half-updated registry.
- **S7 — Registry before host `munmap`.** The guest `munmap` handler removes
  the range from the registry first, then calls host `munmap` (07 §5.1
  `:423-426`); a thread racing the unmap gets a clean registry miss, not a
  stale hit on unmapped host pages. Host-failure handling: §3.4.
- **S8 — The cache is transparent.** The last-region cache (§3.2) may only
  answer "yes, contained" when its generation stamp matches the registry's;
  any doubt falls through to the locked binary search. It changes cost, never
  results.

## 3. Design

### 3.1 Representation and invariants

```c
typedef struct { uint64_t lo, hi; } Region;      /* unchanged, tl.c:61 */
static Region g_regions[MAX_REGIONS];            /* unchanged, tl.c:62 */
static int g_nregions;                           /* live + tombstone slots in use */
static int g_nlive, g_ntomb;                     /* NEW: g_nlive + g_ntomb == g_nregions */
static uint64_t g_regions_gen;                   /* NEW: atomic, bumped once per mutating call */
```

- **I1** Sorted: `g_regions[i].lo < g_regions[i+1].lo` for all `i` — tombstones
  included (a tombstone keeps its old `lo`, `:107`; neighbours bound it
  strictly: previous live `hi ≤ tomb.lo`, next live `lo ≥ old_hi > tomb.lo`).
- **I2** Live intervals (`lo<hi`) are pairwise disjoint and maximal (S3).
- **I3** Tombstones (`lo==hi`) are exactly the slots compaction (§3.5) removes;
  nothing else may create an empty interval.
- **I4** `0 ≤ g_nlive, g_ntomb`, `g_nlive+g_ntomb == g_nregions ≤ MAX_REGIONS`.
  Counters are maintained incrementally under the lock; a debug assert
  recomputes them on compaction.
- **I5** Slots at indices `≥ g_nregions` are never read; both searches bound
  by `g_nregions` (as today `:112`).
- **I6** Every array/counter mutation happens under `g_regions_lock`, and only
  there. `g_regions_gen` is bumped (atomic `__atomic_add_fetch`, release
  semantics matching the `g_store_gen` idiom at `tl.c:135`) **once per mutating
  public call that actually changed the array** — a subset/duplicate `add_region`
  no-op (§3.3) does not bump.
- **I7** Helpers suffixed `_locked` assume the lock is held and never acquire
  it; public entry points never call the public `in_regions`/`strip_pac` while
  holding it (deadlock rule, §3.2).

Search primitives (both O(log n), both `_locked`):

```c
static int region_lower_bound_locked(uint64_t lo);  /* first i with g_regions[i].lo >= lo, or g_nregions */
static int region_candidate_locked(uint64_t a);     /* last  i with g_regions[i].lo <= a, or -1 */
```

`region_candidate_locked` is today's `in_regions` search (`tl.c:113-117`)
extracted. Note why tombstones don't break it: if the candidate is a tombstone
at `t`, the previous live interval ends at `≤ t ≤ a`, so it cannot contain
`[a,a+sz)` for `sz>0`, and the next live interval starts at `≥ old_hi > t`
(the candidate would have advanced to it if `a` reached it). Candidate is a
tombstone ⇒ miss is correct; candidate is live ⇒ containment is decidable from
that one interval (any earlier interval ends `≤ candidate.lo ≤ a`).

### 3.2 `in_regions`: cache fast path + locked binary search

```c
static bool in_regions(uint64_t a, uint64_t sz){
    if(sz==0) return false;
    uint64_t end=a+sz; if(end<a) return false;
    /* fast path: per-thread last-region cache, generation-validated */
    uint64_t gen=__atomic_load_n(&g_regions_gen,__ATOMIC_ACQUIRE);
    RegionCache *c=&tl_region_cache;               /* _Thread_local */
    if(c->valid && c->gen==gen && a>=c->lo && end<=c->hi) return true;
    /* slow path: locked search, copy bounds out, refresh cache */
    pthread_mutex_lock(&g_regions_lock);
    uint64_t gen2=__atomic_load_n(&g_regions_gen,__ATOMIC_RELAXED);
    int i=region_candidate_locked(a);
    bool have = i>=0 && g_regions[i].lo<g_regions[i].hi;
    Region r = have ? g_regions[i] : (Region){0,0};
    pthread_mutex_unlock(&g_regions_lock);
    if(have){ c->lo=r.lo; c->hi=r.hi; c->gen=gen2; c->valid=true; }
    return have && a>=r.lo && end<=r.hi;
}
```

Protocol points:

- **No unlocked array reads, ever.** The current race (§1) is fixed by routing
  every search through the lock. The cache is the only lock-free reader, and it
  stores *copies* of bounds plus a generation, never a pointer/index into the
  array — memmoves and compaction cannot stale it beyond the generation check.
- **Generation race is benign by construction:** the slow path snapshots
  `gen2` under the lock, then caches after unlocking. A writer that bumps the
  generation between snapshot and cache-store leaves a stale stamp; the next
  lookup compares unequal and re-searches. A writer cannot bump mid-search
  (it needs the lock).
- **Only positive candidates are cached.** Misses (below the first interval,
  in a gap, candidate is a tombstone) are not cached — gap/host-PC probes
  re-search at O(log n). A live candidate whose interval doesn't fully contain
  `[a,a+sz)` (straddle) *is* cached: repeat straddle probes then fail fast
  from the cache bounds check instead of re-searching. Negative caching is a
  possible phase-2, gated on measurement; do not build it speculatively.
- **Why the cache wins here:** `run_interp`'s fetch check (`tl.c:1228`) and
  `rd_mem`/`wr_mem` (`:129/:136`) walk sequentially inside one interval for
  long stretches (a function's code, a stack, a V8 code range). Hits are O(1);
  a control transfer to another region, a host call (`strip_pac`, `:288`), or
  a registry mutation costs one O(log n) search and re-primes the cache.
  Load-phase churn bumps the generation constantly while `n` is small — the
  slow path is then cheap anyway.
- **Deadlock rule (I7):** no code holding `g_regions_lock` may call public
  `in_regions` (hence not `strip_pac` either). Today's lock-holding sites are
  `add_region`, `remove_region_range`, and the `mmap(MAP_FIXED)` block
  (`tl.c:1056-1064`) — the last switches to `region_contains_locked` (§4). The
  `_locked` suffix is the audit mechanism: grep for `in_regions(` inside any
  locked region at review time.
- Fallback alternative if profiling condemns even miss-path locking (many
  guest threads faulting in disjoint regions): `pthread_rwlock` read side in
  place of the mutex on the slow path. The API and cache protocol above do not
  change; decide by measurement (§6.5), not now.

### 3.3 `add_region`: lower-bound insertion + merge/absorb

```
add_region(lo, hi):                      /* signature unchanged */
  if hi <= lo: return                    /* no-op, no gen bump */
  lock
  idx = lower_bound(lo)
  first = idx; last = idx-1              /* span [first..last] to absorb; empty initially */
  mlo, mhi = lo, hi
  if idx>0 and live(idx-1) and g[idx-1].hi >= lo:      /* overlap or touch on the left */
      first = idx-1; last = idx-1
      mlo = g[idx-1].lo; mhi = max(hi, g[idx-1].hi)
  j = idx
  while j < g_nregions and g[j].lo <= mhi:             /* absorb forward; mhi may grow */
      if live(j): mhi = max(mhi, g[j].hi)              /* tombstones never extend mhi */
      last = j; j++
  if last >= first:                    /* merging (incl. resurrecting a tombstone at lo) */
      if first==last and live(first) and g[first]=={mlo,mhi}:
          unlock; return               /* subset/duplicate: array unchanged, no bump */
      count live/tomb in [first..last]           /* for counter fix-up, before overwrite */
      g[first] = {mlo, mhi}
      delete slots (first,last] with one memmove; g_nregions -= last-first
      fix counters: live += 1-live_absorbed; tomb -= tomb_absorbed
      bump gen; unlock; return
  /* disjoint insert at idx */
  if g_nregions == MAX_REGIONS:
      compact_locked()                 /* §3.5; then RECOMPUTE idx (order preserved, indices shift) */
      if still full: unlock; print lo/hi + counters; exit(126)     /* S6 */
  memmove insert at idx; g[idx]={lo,hi}; g_nregions++; g_nlive++
  churn check (§3.5 T2); bump gen; unlock
```

Edge cases this formulation must get right (each is a §6 test):

- **Touch merges:** left neighbour with `hi == lo`, or next interval with
  `lo == mhi`, merges (S3 maximality). Half-open arithmetic: overlap/touch is
  `prev.hi >= lo` / `next.lo <= mhi`, not `>`.
- **Tombstone at exactly `lo`** is the lower-bound hit itself, absorbed and
  resurrected in place — no new slot, `g_ntomb--`, `g_nlive++` via the counter
  fix-up. A tombstone strictly inside `[mlo,mhi]` is absorbed by the forward
  walk (its empty point satisfies `lo_j ≤ mhi`) without extending `mhi` — it
  must not "bridge" to an interval beyond it that `mhi` doesn't reach.
- **Tombstone before `idx`** (empty point `< lo`) is never absorbed: it can't
  touch `[lo,hi)`, and the left-merge test requires a *live* neighbour.
- **Cascade:** absorbing a live interval extends `mhi`, and the `while`
  condition re-reads `mhi` — a chain of touching intervals collapses in one
  pass, then one `memmove` deletes the whole span (today's code memmoves once
  per absorbed interval, `tl.c:74-78`).
- **Subset add is a no-op** (`MAP_FIXED` commit inside a V8 reservation, 07
  §4.1): merged == the containing interval, detected before any write, no gen
  bump — so a commit storm inside a reservation does not invalidate every
  thread's cache.
- **Capacity is checked only on the insert path.** Merging at a full table
  shrinks or holds the count and always succeeds (preserves today's ordering,
  `tl.c:70` before `:82`).

Complexity: O(log n + absorbed + shift). The shift is O(n) worst case but
inserts are load/`mmap`-time events, not per-instruction; merges against a big
reservation are O(log n).

### 3.4 `remove_region_range` / `munmap`: tombstones

```
remove_region_range(lo, hi):              /* signature unchanged; callers: munmap handler, TLS teardown (06) */
  if hi <= lo: return
  lock
  start = lower_bound(lo)
  if start>0 and live(start-1) and g[start-1].hi > lo: start--    /* left overlappper */
  changed = false
  for i = start; i < g_nregions and g[i].lo < hi; i++:
      if tombstone(i) or g[i].hi <= lo: continue                  /* empty/left of range */
      if g[i].lo < lo and g[i].hi > hi:                           /* straddle → split */
          if g_nregions == MAX_REGIONS:
              compact_locked(); restart scan from scratch         /* indices shifted; S6 exit if still full */
          insert {hi, g[i].hi} at i+1 (memmove); g[i].hi = lo
          g_nlive++; changed=true; break                          /* nothing later can overlap */
      elif g[i].lo < lo: g[i].hi = lo; changed=true               /* left-partial survivor */
      elif g[i].hi > hi: g[i].lo = hi; changed=true               /* right-partial survivor */
      else: g[i].hi = g[i].lo; g_nlive--; g_ntomb++; changed=true /* fully covered → TOMBSTONE */
  churn check (§3.5 T2)
  if changed: bump gen
  unlock
```

- **Tombstone ⇔ fully covered.** Partial overlaps produce trimmed *live*
  survivors, never tombstones. The right-partial trim (`g[i].lo = hi`) keeps
  I1: the previous interval ends `≤ old_lo < hi`, the next starts
  `≥ old_hi > hi`. The left-partial trim keeps `lo`, so order is untouched.
- **Walk range is overlaps-only:** from the left overlappper, while `lo_i < hi`
  — everything starting at/after `hi` is untouched (half-open: an interval
  starting exactly at `hi` does not overlap `[lo,hi)`).
- **Split-at-capacity** compacts then restarts the scan (simpler and safer than
  adjusting `i` across a compaction); still-full is the S6 loud exit, replacing
  today's silent truncation (`tl.c:102`).
- Cost: O(log n + overlapped + one memmove iff split). The common V8 cases —
  discarding a whole committed subrange (tombstone, no memmove) and the
  reservation teardown (overlap walk over its subranges) — never shift the
  array on the tombstone path.

Guest `munmap` handler order (S7), replacing `tl.c:1075-1079`:

```
munmap(addr, len):
  if len==0 or addr+len overflows: return -1/EINVAL (guest errno), touch nothing
  remove_region_range(addr, addr+len)        /* registry first (S7) */
  r = host munmap(addr, len)
  if r != 0: add_region(addr, addr+len)      /* best-effort restore; return r with host errno */
  return r
```

The restore-on-failure re-add may coalesce across what were split boundaries —
accepted and documented: host `munmap` on a range the registry just validated
fails only on kernel/invariant breakage, where a slightly coalesced registry
beats a permanently deregistered-but-mapped range. Range validation
(`region_range_registered`, 07 §5.2) is the mprotect/munmap handler family's
own work; this spec only fixes the ordering and the removal mechanics.

### 3.5 Compaction (tombstone reclamation)

```
compact_locked():            /* lock held; does NOT bump gen itself — caller bumps once */
  w=0; for r in 0..g_nregions-1: if live(r): g[w++]=g[r]
  zero slots [w, g_nregions)         /* deterministic tail for debug */
  g_nregions = w; g_ntomb = 0; (g_nlive unchanged)
  return slots_reclaimed
```

Triggers, evaluated only inside mutating calls (never on the lookup path):

- **T1 capacity:** an insert (§3.3) or split (§3.4) needs a slot and
  `g_nregions == MAX_REGIONS` — compact once, retry; still full ⇒ S6 exit.
- **T2 churn:** after any mutation that created tombstones, if
  `g_ntomb ≥ 1024 and g_ntomb > g_nlive`, compact before returning. Amortised
  bound: reaching the trigger took `> g_nlive` tombstone creations since the
  last compaction, each O(1) extra work charged against the O(n) sweep — O(1)
  amortised per `munmap`. The 1024 floor keeps tiny registries (the
  `make test` guests) compaction-free.

No background thread and no reader-side compaction: a sweep under the lock is
a load/`mmap`-time pause, invisible next to the syscalls that trigger it.

## 4. Integration points (small, mechanical)

- `g_regions_lock` + `g_nregions` readers outside the block: only the
  `mmap(MAP_FIXED)` containment scan (`tl.c:1056-1064`) — replace its loop with
  `region_contains_locked(a, len)` (candidate + containment, S1) under the same
  lock acquisition. Its semantics (single-interval containment) are unchanged.
- All `add_region` call sites keep their signature: segments (`tl.c:576`),
  stacks (`:2296`, `:2672`), `mmap` (`:1068`). `remove_region_range` callers
  (guest `munmap`, TLS teardown per `agents-next/06` §6.4) likewise.
- `strip_pac` (`tl.c:288`) and `import_name_for_pc`'s guard (`:253`) call
  public `in_regions` — unchanged, they simply get the cached/locked version.
  (The M1.5 ordering question for odd PCs — `agents-next/30` S4 — is a
  behaviour change owned elsewhere; nothing here pre-empts it.)
- Debug counters (cache hits/misses, compactions, peak tombstones) printed
  only under the existing `TL_TRACE_IMPORTS` exit summary, if added at all —
  acceptance (§6.5) needs the hit count; keep it to one line.

## 5. Forward compatibility with registry v2 (07 §5.1)

07's v2 adds two columns to `Region`:

```c
typedef struct { uint64_t lo, hi; uint32_t guest_prot; uint32_t kind; } Region;
```

This spec is deliberately inert under that change, with two hooks:

- **Merge predicate centralised.** §3.3's absorb test becomes
  `overlap_or_touch(a,b) && a.guest_prot==b.guest_prot && a.kind==b.kind`
  (07 coalesces adjacent *equal-prot* entries; requiring equal `kind` too
  preserves segment/map provenance). Overlapping intervals with *different*
  prot must be split/clipped, not expanded over — that logic is 07 §5.2's
  `region_replace`, not this spec. Until v2 lands, the predicate is
  unconditionally true (today's behaviour).
- **Search, tombstones, compaction, cache are field-agnostic.** Binary search
  keys on `lo` only; a tombstone is `lo==hi` regardless of the other columns;
  compaction copies whole entries. Entry size 16 B → 24 B raises `memmove`
  cost linearly — still confined to insert/split/compaction paths.

One v2 consequence must not be smuggled in silently: prot splits create
*adjacent* live intervals with different prot, and S1's single-interval
containment then returns false for an access straddling the boundary even when
both sides are readable. Whether that is acceptable (all interpreter accesses
are ≤8 B and prot boundaries are page-aligned, so only a boundary-crossing
access notices) or `in_regions` must grow a need-prot-aware multi-interval
walk is a registry-v2 decision for 07's implementer — flagged here as R7 so it
is made explicitly, not inherited by accident.

## 6. Acceptance tests and measurement

Fixtures follow the existing pattern (`tests-src/*.c` → `testdata/*.arm64` via
the Makefile `guest-tests` loop); `make test` green throughout is the M5
precondition (`agents-node/20:274-275`). New guests are manual-exit-code
fixtures unless noted.

1. **Split/trim/tombstone core (`tests-src/regions_test.c`).** Guest: `mmap` a
   large `PROT_NONE` reservation; `MAP_FIXED`-commit two small RX pages inside
   it holding `mov x0,#1; ret` / `mov x0,#2; ret` bytes (07 §8.1–8.2 shapes);
   call both (subset adds against the reservation — no registry growth,
   exercising §3.3's no-op path). `munmap` the *middle* of a third committed
   range spanning both survivors: left and right remain callable and return
   their values (trim + split, S5). Branch into the removed middle → exit 139
   via the registry miss path, not 126 (the harness asserts the code). Re-`mmap`
   the same VA `MAP_FIXED`, verify fresh zeros, write new code, call it
   (tombstone resurrection, S4). Repeat the commit phase 2000× at distinct
   offsets first, to prove hundreds-of-commits behaviour (07 §8.2 regression).
2. **Churn/compaction (`tests-src/regions_churn.c`).** Loop: commit a page in
   the reservation at a rotating offset, execute it, `munmap` it — 10000
   iterations. Distinct VAs accumulate tombstones past the T2 floor (1024) and
   would exhaust any tombstone-per-slot scheme's patience long before 65536
   only if compaction were broken. Acceptance: completes, exit 0, no
   "region registry full" in stderr, survivors still execute; the §4 counter
   line (if implemented) shows compactions > 0 and peak tombstones bounded.
3. **Existing suite + concurrency.** `make test` ×3, byte-identical
   hello/fib/args/malloc/float/neon/thread outputs (`agents-node/20` §3
   preamble conventions). `thread_test` is the concurrent-reader smoke test
   for §3.2: guest threads executing in their own stacks while the main thread
   `mmap`s/`munmap`s — run the churn fixture's thread variant (or `thread_test`
   under repetition ×20) with no spurious 126/139.
4. **Capacity loudness.** A debug-only manipulation is *not* required: force
   T1 by temporarily lowering the cap in a scratch build (or via the churn
   fixture with >cap distinct live commits) and confirm exit 126 with counts
   printed, and — the regression that matters — that a split at capacity after
   compaction succeeds instead of truncating (today's `tl.c:102` bug). State
   the scratch-cap method in the test comment; do not ship a lowered cap.
5. **Speed, per M5 protocol.** `loop.c` calibration guest (`agents-node/20`
   M0): 200M steps, no trace, before/after MIPS. Required: no regression >5%
   on `loop.c` (pure-guest fetch path — the cache must not lose to the plain
   unlocked binary search there; if it does, the gen load is the suspect, not
   the search). Plus a regions-heavy measurement: the §6.1 fixture scaled to
   thousands of committed intervals, wall-timed ×3 — report `g_nregions`/
   `g_nlive`/`g_ntomb`, cache hits vs misses (target: hits dominating on the
   execute loops), and the delta vs the pre-change tree. Improvement must grow
   with interval count; a flat result at 2000 intervals means the cache/search
   isn't being exercised, investigate before claiming the milestone.
6. **Node gates when available.** M3/M4 outputs byte-identical to the pinned
   bottle goldens (`agents-node/20` §3-M3/M4); V8's
   reservation + `MAP_FIXED` commit + subrange `munmap` diet (07 §4.1) is the
   real-world version of tests 1–2.

## 7. Risks and sequencing

| # | Risk | Mitigation |
|---|---|---|
| R1 | Implementing the search without the lock protocol (keeping today's unlocked reads) — the race just gets faster | §3.2 is normative: locked search + gen-validated cache; review greps for direct `g_regions[` access outside `_locked` helpers (§4) |
| R2 | Stale per-thread cache across a mutation (missed gen bump on some path — e.g. compaction called from the T1 retry) | I6: bump once per mutating call, compaction explicitly defers to its caller (§3.5); counters/assert in debug; §6.3 concurrent churn test |
| R3 | Merge absorbing a tombstone "bridging" into a gap it doesn't reach, or extending across a not-quite-touching interval | Forward walk separates live-extension from tombstone-absorption (§3.3); §6.1 middle-`munmap` + re-commit cases |
| R4 | Split at capacity truncating a survivor (today's bug) or corrupting counters | Compact-and-restart + S6 loud exit (§3.4); §6.4 scratch-cap test |
| R5 | Deadlock: public `in_regions` called under `g_regions_lock` (directly or via `strip_pac`) | `_locked` naming discipline (I7); §4 audit list; slow path is the only lock acquisition |
| R6 | `munmap` registry-first + host failure leaves registry ahead of host (restored by coalescing re-add) | Documented §3.4; failure on a validated range is an invariant break, not a guest-visible path |
| R7 | Registry v2 prot-split adjacency silently breaking S1 straddle semantics | §5: the decision belongs to 07's implementer, made explicitly; this spec's predicate hook is where it lands |
| R8 | Working-tree churn: parallel M5 work (`tl.c:59-125` region block, `agents-next/30` imports block, TLS `agents-next/06` region calls) is uncommitted and adjacent | Re-grep all sites at implementation time; keep the diff confined to the region block + the two handler touch-points (§4) |

Sequencing within M5: alongside M5.1 (`sigsetjmp` fast path — once validated
accesses stop re-arming the handler, `in_regions` is the remaining per-access
cost, which is this spec) and before the `agents-next/33` block-cache decision
(blocks will need their own invalidation generation; registry generations are
not a substitute). It does not gate M3/M4 correctness work — the current
unlocked search is *correct enough* single-threaded — but it gates trusting
any multi-threaded churn run (guest threadpool + V8 arenas, `agents-node/20`
M4) and honest M6 wall-time projections.
