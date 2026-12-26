# 48 — Region registry caps: raise `MAX_REGIONS`, fail loud, reuse tombstones on `munmap`

| | |
|---|---|
| Agent | 48/50 — region registry cap spec |
| Owns | The guest region registry's capacity contract: the raised cap, the loud-failure rule that replaces silent drop, and tombstone accounting/reuse across `munmap` churn. **Nothing else: no prot/kind columns (Registry v2, `agents-node/07` §5.1 / `agents-node/19` §6.1-P0.2), no `mmap`/`mprotect` policy changes, no dynamic-growth allocator.** |
| Inputs | `agents-node/07-v8-jit-mmap.md` §0.4, §3, §8 item 2 (256-cap exhaustion by `MAP_FIXED` commits), `agents-node/19-v8-sandbox.md` §2.1, §4-I6/I9, §5-R7, §6.1-P0.2 (same cap, sandbox-scale region counts), `agents-node/11-tls.md` §5.5 step 3 + §7.4 (TLS-block region estimate; `region_remove` prerequisite), `agents-next/42-worker-threads.md` §5.4/WK7 + gate W5 (thread-churn stack leak), `agents-next/06-tpidr-tcb.md` §9.1 (durable fix coordinated, not duplicated), `src/tl.c` region code (`add_region`, `remove_region_range`, `in_regions`, `g_regions_lock`) |
| Output | This design. No code in this document's diff. Gates in §5 are the acceptance criteria. |

**Decision in one paragraph:** the 256-entry registry was never a sizing choice —
it is exhausted by a single V8 code-range reservation with a few hundred
`MAP_FIXED` commits (`agents-node/07` §8 item 2: "Repeat 300 commits
(registry-cap regression)"), and the old `add_region` then *silently dropped*
every further region, so valid guest code failed the interpreter's
"pc in guest memory" fetch check with a mislabelled exit 126
(`agents-node/07` §3; `agents-node/19` §4-I6). The fix is a trio, none of
which works alone: **(1) raise the cap 256 → 65536**, **(2) exhaustion is a
loud, labelled fatal** (diagnostic naming cap/live/tombstone counts + the
rejected range, exit 126) applied identically on the add and the
split-on-`munmap` paths, and **(3) `munmap` leaves a tombstone slot that
`add_region` reclaims in place (with compaction as backstop)**, so
create/destroy churn — isolates, workers, threads — cannot leak slots until
the cap trips on live data. Raising the cap alone only moves the silent
failure further from its cause.

---

## 1. The failure, as documented (baseline: `MAX_REGIONS 256`, silent drop)

Baseline code (as cited by both input docs, `src/tl.c` at their writing):
fixed `Region g_regions[256]`, append-only `add_region` guarded by
`if (g_nregions < MAX_REGIONS)` — past the cap the region simply was not
recorded.

Why real guests hit it:

- **V8 JIT commits** (`agents-node/07` §0.4, §3 table): a Strategy-B guest
  commits code pages with repeated `mmap(MAP_FIXED, RWX)` inside its
  reservation; each commit appends an overlapping entry. "Counter silently
  stops at 256… guest branch into JIT page after table full → exit 126
  although the page is valid." 300 commits is the doc's own regression
  fixture (§8 item 2) — i.e. the cap fails on the *second* page of real
  tier-up work, not on an adversarial guest.
- **Sandbox-scale region counts** (`agents-node/19` §2.1, §4-I9, §5-R7):
  cage commits, backing-store chunks, Wasm memories, EPT/TPT/JSDT tables,
  the code range — "256-cap silent drop turns a long-running V8 guest into
  a lottery once allocator regions exceed the cap" (§4-I6). P0.2 there
  already prescribes the shape: "a dynamic table… `add_region` past-cap
  must become impossible (grow or fatal)".
- **TLS/thread regions before Node even starts** (`agents-node/11` §7.4):
  ~6–10 TLS images × ~12 guest threads ≈ 120 block regions + TCBs +
  images/stacks already registered — over half the old cap consumed by
  thread infrastructure, with `region_remove` named as a prerequisite
  because stale entries "would fake-validity for reused VAs" (§5.5 step 3).

The failure signature is the worst kind: the host mapping exists and is
valid, the registry says it is not guest memory, and the process dies at
the *fetch* check (exit 126, "not in guest memory") whose text blames the
guest PC, not the registry. Nothing in the log distinguishes "guest jumped
to garbage" from "tl forgot a mapping it made itself" (`agents-node/19`
R7). The mirror-image bug — `munmap` with no registry removal at all —
keeps dead ranges fake-valid, so a later host allocation reusing the VA
reads as guest memory (same §5.5 step 3).

## 2. State at writing, and the gaps this spec closes

The working-tree `src/tl.c` has already landed the first half of the trio
(cite by name; line numbers drift):
`MAX_REGIONS 65536` (16 B/entry ≈ 1 MiB BSS); sorted insert with
overlap/adjacency merge in `add_region`; loud fatal on genuine overflow
(`guest region registry full (%d regions)…`, exit 126, after merge);
`remove_region_range` with tombstone-on-full-cover; binary-search
`in_regions`; guest `munmap` handler calling it only after host success.

Four gaps remain, and they are exactly where the old bug re-enters in
churn-shaped form:

| # | Gap | Consequence |
|---|---|---|
| G1 | Tombstones are counted in `g_nregions` and never deliberately reclaimed or compacted — reuse happens only incidentally when a merge overlaps the tombstone's `lo` | Create/destroy churn (isolate dispose, worker churn `agents-next/42` W5, `agents-node/19` §8.5's 20× create/destroy) exhausts slots while live regions are few; the loud fatal then fires on a healthy guest |
| G2 | Interior-split in `remove_region_range` (removing the middle of a region) needs a new slot for the right fragment; at cap it silently keeps only the left fragment — the right part vanishes from the registry while its host pages stay mapped | The original silent-drop bug, resurrected on the remove path: valid memory, fetch-check 126, no diagnostic |
| G3 | `guest_thread_entry`'s stack teardown host-`munmap`s the guest stack without `remove_region_range` | One stale *live* slot leaked per guest thread ever created (`agents-next/42` §5.4/WK7); 200 sequential workers ⇒ 200 dead stack regions fake-validating reused VAs |
| G4 | One counter (`g_nregions` = slots incl. tombstones) feeds both the search bound and the fatal diagnostic (cap value only) | Logs cannot distinguish genuine live exhaustion ("guest really has 65536 regions") from churn leak (G1/G3) — the two need different fixes |

Plus a pre-existing race this spec must not worsen:
`in_regions` binary-searches without `g_regions_lock` while `add_region`/
`remove_region_range` mutate under it (`agents-node/07` §5.1 flagged this;
compaction's index shifts make it strictly worse — §3.6).

## 3. Normative spec

### 3.1 Raise the cap: 256 → 65536, build-time overridable for fixtures

- `#define MAX_REGIONS 65536` as the default, under an `#ifndef
  TL_MAX_REGIONS` guard so fixtures can build with `-DTL_MAX_REGIONS=64`
  etc. (§5 R2/R3/R5 depend on tripping the cap without 65537 mappings).
  No runtime env knob: the cap is a `tl`-internal invariant, and an env
  value would make gate results non-reproducible across runs.
- Sizing rationale, worst observed consumers: loader segments/deps (tens);
  guest stacks (1/thread + main); TLS blocks (~120 at node scale,
  `agents-node/11` §7.4); V8 regions — one reservation entry plus
  sub-commits/backing stores/Wasm memories/tables (hundreds live at once,
  thousands cumulative under churn). 65536 is ≥100× the live estimate and
  256× the old cap, at ~1 MiB static cost (16 B × 65536). If Registry v2
  widens the entry (prot/kind, `agents-node/07` §5.1), ~2 MiB BSS is still
  trivial; re-derive the number then, not now.
- Static array (not malloc-grown) in v1: `add_region` is called from the
  loader and stack setup where a growing allocator's failure would need a
  second error path. Dynamic grow-or-fatal (`agents-node/19` P0.2) is the
  accepted follow-on when v2 lands; it must preserve §3.3/§3.4 semantics
  byte-for-byte (merge → reclaim → compact → loud fatal).

### 3.2 Counters and invariants

Maintain, under `g_regions_lock`:

- `g_nregions` — slots in use (live + tombstones); the binary-search bound.
- `g_nlive_regions` — live entries only (new). Tombstones =
  `g_nregions - g_nlive_regions`, computed, never stored separately.

Invariants (checked by construction; asserted in debug builds if the
codebase adds asserts):

1. Slots sorted by `lo`; live intervals non-overlapping.
2. A tombstone is an empty interval `lo == hi` at its former `lo`,
   interleaved consistently (prev live `hi ≤ lo` ≤ next live `lo`).
   `in_regions(a, sz≥1)` never matches a tombstone: the candidate slot
   (last `lo ≤ a`) with `a + sz > hi` correctly reports false, including
   `a == tombstone.lo` and `a` in the hole after a tombstone.
3. Every transition updates both counters in the same critical section:
   new live `++g_nregions, ++g_nlive`; tombstone `−live` only;
   reclaim `+live` only; merge-collapse `−both` per slot freed;
   compaction sets `g_nregions = g_nlive`.

### 3.3 `add_region` allocation order (the cap contract)

Under `g_regions_lock`, in this exact order — a later step runs only if
all earlier ones cannot place the region:

1. **Merge.** Overlap or adjacency (`lo == other.hi` or `hi == other.lo`)
   with live regions: extend in place, collapse any following regions
   swallowed by the extension (existing behaviour). Success here must
   work *even at cap* — merging frees slots, never needs one. (§5 R4.)
2. **Reclaim a tombstone.** If the merged span covers a tombstone's `lo`
   (the common churn case: re-`mmap` at a just-`munmap`ped VA, the
   `agents-node/07` §4.2 recommit pattern), reuse that slot in place:
   `lo = min(lo, tomb_lo)`, `hi = max(hi, tomb_hi)`, `++g_nlive`. No
   insertion shift, no new slot.
3. **Compact, then retry as insert.** If `g_nregions == MAX_REGIONS` and
   tombstones exist, compact (§3.5) and re-attempt step 4 once.
4. **Insert** at the sorted position (existing memmove shift) if a slot
   is free.
5. **Loud fatal** (§3.4) with `op=add`. Never return with the region
   unrecorded.

`hi <= lo` (empty registration request) stays a no-op return, as today —
it is not an allocation failure.

### 3.4 Loud failure: one helper, both paths, exit 126

```c
/* caller holds g_regions_lock; helper unlocks before dying */
static void region_registry_full(uint64_t lo, uint64_t hi, const char *op){
    int slots = g_nregions, live = g_nlive_regions;
    pthread_mutex_unlock(&g_regions_lock);
    fprintf(stderr,
      "tl-run: guest region registry full (cap %d, live %d, slots %d, "
      "tombstones %d) op=%s rejected [%#llx,%#llx)\n",
      MAX_REGIONS, live, slots, slots-live, op,
      (unsigned long long)lo, (unsigned long long)hi);
    exit(126);
}
```

Rules:

- **Same helper for add-overflow and split-overflow** (`op=add` /
  `op=split`, §3.6) — one text format, greppable in gates
  (`agents-next/42` W5 asserts its absence). The diagnostic must be
  lexically distinct from the fetch check's "pc not in guest memory"
  exit 126 at the interpreter loop head, so the two 126s are separable
  in logs by grep alone.
- **Exit, never guest-visible ENOMEM.** `add_region`'s callers are the
  segment loader, guest-stack setup, and the guest-`mmap` handler. The
  first two have no guest caller to return an error to; in the third the
  host mapping already succeeded, so returning `-ENOMEM` without rolling
  the host `mmap` back would leak host VA and misattribute a `tl`
  bookkeeping failure to the guest allocator. Registry exhaustion is a
  `tl`-internal invariant failure ⇒ process-fatal and labelled, the
  house pattern for `tl` faults (`agents-next/42` WK4). A future v2 may
  map the guest-`mmap` call site to ENOMEM *only* with host rollback —
  explicitly out of scope here.
- **Atomicity:** on the fatal path nothing is half-inserted; capacity
  checks happen before mutating entries (§3.6), so the helper is safe to
  later convert to a status return without auditing partial states.

### 3.5 Tombstones on `munmap`: transitions, reuse, compaction

`remove_region_range(lo, hi)` cases for a live region `[a, b)` overlapped
by the removal `[c, d)`:

| Case | Result | Counter effect |
|---|---|---|
| Full cover (`c ≤ a`, `d ≥ b`) | **Tombstone**: `hi := lo` (slot retained) | `−live` |
| Right survivor (`c ≤ a < d < b`) | `lo := d`, same slot | — |
| Left survivor (`a < c < b`, `d ≥ b`) | `hi := c`, same slot | — |
| Interior hole (`a < c < d < b`) | Split: left `[a,c)` keeps the slot; right `[d,b)` takes a slot per §3.6 | `+live` (+ `+slots` unless compacted/reclaimed first) |

Normative points:

- **Host first, registry second.** The guest-`munmap` handler tombstones
  only after the host `munmap` returns 0 (current shape): a failed host
  unmap must not diverge the registry from the address space. (Inverse
  on the add side: register only after host `mmap` success.)
- **Every `tl`-internal unmap of a registered range pairs with
  `remove_region_range`** — the guest-`munmap` handler, TLS-block
  teardown when `agents-node/11` §5.5 lands (its step 3 already demands
  it), and **the guest-thread stack teardown (G3)**: after the stack
  `munmap` succeeds, `remove_region_range(stk, stk + stacksz + 0x1000)`.
  The main-thread stack is process-lifetime and needs no pairing.
  (Not to be conflated with `agents-next/22` §2.3's *image* registry
  tombstones — different table, same word; this spec owns only the
  region table.)
- **Compaction** (`compact_regions_locked`): stable left-pack of live
  entries preserving order, zero the tail slots, `g_nregions =
  g_nlive_regions`. Triggered *only* when a slot is needed at cap
  (§3.3 step 3 / §3.6) — never periodically. Worst case is bounded
  (65536 × 16 B memmove ≈ 1 MiB, microseconds) and amortized: step-2
  reclaim absorbs ordinary churn without ever compacting. Log one line
  under `TL_TRACE_IMPORTS=1` (`region registry compacted: live %d,
  reclaimed %d tombstones`) so R2 (§5) can prove the path fired.

### 3.6 Split capacity: check before mutating, fatal as `op=split`

The interior-hole case is the only remove path needing a slot. Order of
operations, all under the lock:

1. If a slot is free, or tombstones exist to compact away: compact if
   needed, then split.
2. Else (`slots == cap`, all live): call
   `region_registry_full(a, b, "split")` **before touching any entry** —
   G2's silent truncation (keep left, drop right) is removed, not
   reproduced.

Retaining the right fragment matters beyond tidiness: registry-only
`mprotect` and the `MAP_FIXED`-containment check both consult the table
(`agents-node/07` §5.2), and a dropped fragment makes later VM ops on
valid guest memory fail validation.

### 3.7 Locking

- All mutations (add / remove / split / compact / reclaim) under
  `g_regions_lock`, held only around table operations — never across a
  host call or guest interpretation (`agents-next/42` WK6 lock audit).
  Today's call shape already satisfies this (host `mmap`/`munmap` first,
  lock second); keep it.
- `in_regions` **takes `g_regions_lock`** (closes G5/the §2 race).
  Deadlock audit required at implementation time: no existing caller
  holds the lock when calling `in_regions` (the `MAP_FIXED` containment
  scan in the `mmap` handler and `strip_pac` must be checked — they
  acquire/release independently today). The cost (one uncontended mutex
  per fetch/load/store check) is accepted for v1; replacing it with an
  epoch/RCU snapshot belongs to the perf batch (`agents-next/33` §6,
  M5.2 "O(1)-ish `in_regions`"), which must preserve the counters and
  invariants of §3.2 regardless of mechanism.
- Tombstone transitions are the race-friendly shape: a slot changing
  live→empty→live at fixed `lo` never moves other entries, so even a
  hypothetical future lock-free reader sees a consistent sorted array;
  compaction/insert shifts are the parts that genuinely need the lock.

## 4. Explicitly rejected

| Design | Why rejected |
|---|---|
| Raise cap only (256 → 65536, keep silent drop) | Churn still leaks to any finite cap (G1/G3), and when it trips the failure is again a mislabelled fetch-126 far from the cause. The cap number was never the bug; the silence was. |
| Dynamic `realloc` growth now | `agents-node/19` P0.2's end-state, but it changes entry ownership/lifetime while Registry v2 (prot/kind) is unsettled, and needs a grow-failure path in loader/stack callers. Static-raise + loud fatal + tombstone reuse is sufficient for every gate in §5; grow-or-fatal lands with v2 (§3.1). |
| Return `-ENOMEM` to guest on registry-full | No call site can usefully receive it (§3.4): loader/stacks have no guest caller; guest-`mmap` needs host rollback first. Silent-or-misattributed ENOMEM is the failure mode being removed. |
| Erase-and-shift on `munmap` (no tombstones) | Every unmap memmoves the tail (O(n) per free — the churn case), invalidates slot indices any reader may hold, and throws away the reclaim-in-place fast path (§3.3 step 2). Tombstone + at-cap compaction gets the same bounded memory with O(1) common cases. |
| Runtime env-tunable cap (`TL_MAX_REGIONS` env) | Makes gate outcomes depend on invocation env; fixtures need the build-time override (§3.1), production needs reproducibility. |

## 5. Acceptance gates

All fixtures ×3 identical runs (house rule). Tiny-cap builds use
`-DTL_MAX_REGIONS=<n>` (§3.1); tag each gate with the cap it was built at.

| Gate | Fixture | Expected | Proves |
|---|---|---|---|
| R1 | `agents-node/07` §8 item 2 verbatim: reservation + 300 `MAP_FIXED` commits at offsets, execute bytes from first/last commit | Exit 0, correct results (fails at old 256 with fetch-126) | §3.1 raise; merge/insert at scale |
| R2 | Churn at tiny cap (e.g. 64): ×1000 loop of {anon `mmap` 1 page → write/execute → `munmap`}, VAs reused by the host allocator naturally; second variant: `mmap` 3 pages → `munmap` middle → re-`mmap` middle (split + merge) | Exit 0, no `registry full` line; with `TL_TRACE_IMPORTS=1` at least the reclaim path exercised (compaction line acceptable, fatal not) | §3.3 step 2 + §3.5 tombstone transitions incl. split/merge |
| R3 | Exhaustion, tiny cap (e.g. 32): guest `mmap`s 40 distinct non-adjacent pages; twin fixture fills to cap then interior-`munmap`s one region | Stderr contains `guest region registry full (cap …, live …, slots …, tombstones …) op=add` (twin: `op=split`), rejected range shown; exit 126; text does **not** match the fetch-check diagnostic; no SIGSEGV | §3.4 loud fatal both paths; G2 closed (split dies loud, not truncated) |
| R4 | At-cap merge: tiny cap built near-full with adjacent regions, then `mmap` overlapping/adjacent to an existing region | Exit 0 (merge path, §3.3 step 1), region usable | Merge-before-cap-check ordering |
| R5 | Thread churn (G3 regression): synthetic guest spawns + joins 200 sequential guest threads (`pthread_create`/`join`), tiny cap (e.g. 128) | Exit 0, no `registry full`; fails if stack teardown doesn't tombstone (200 leaked live slots > cap) | §3.5 stack pairing; `agents-next/42` WK7/W5 prerequisite |
| R6 | Real-guest smoke at default cap: `agents-node/07` §8 item 8 (Node hello-world + JIT-forcing workload) and the `agents-next/42` W1 eval-worker probe | Normal output, exit 0, stderr free of `registry full`; R5's worker-count growth (W4/W5) stays clean | No regression on the guests that motivated the cap |

Bisect kit if R3's twin fixture misbehaves: `op=split` absent + later
fetch-126 ⇒ G2's truncation still present (grep `remove_region_range`
for a cap branch that mutates before checking); `op=add` at low `live`
with high `tombstones` ⇒ reclaim/compaction not firing (§3.3 steps 2–3).

## 6. Work list (in order)

| ID | Change | Gate |
|---|---|---|
| RC1 | Verify cap raise in tree (`MAX_REGIONS 65536` + merge-then-check in `add_region`); add the `#ifndef TL_MAX_REGIONS` fixture override | R1, R4 |
| RC2 | `g_nlive_regions` counter + §3.2 invariant updates at every transition site | R3 (counts in diagnostic) |
| RC3 | Tombstone reclaim in `add_region` (§3.3 step 2) + `compact_regions_locked` (§3.5) with trace line | R2 |
| RC4 | `region_registry_full` helper (§3.4); split pre-check in `remove_region_range` (§3.6), deleting the silent-truncate branch | R3 |
| RC5 | Pair stack teardown with `remove_region_range` (G3); take `g_regions_lock` in `in_regions` with the §3.7 deadlock audit | R5, R6 |

Deliberately not in the work list: prot/kind columns or
equal-prot-only merging (v2 — note tombstones carry no prot, so v2's
reclaim path must stamp the new region's prot/kind when reusing a slot);
dynamic growth; guest-visible ENOMEM mapping; any `mprotect` semantics
(`agents-node/07` §5.2). This spec changes *capacity bookkeeping only* —
every guest-visible result is unchanged except that registry-full becomes
a labelled `tl` fatal instead of a silent drop or a decayed fetch-126.

## 7. Risks and open questions

1. **Registry v2 multiplies live entries** (`agents-node/19` P0.2 kinds:
   sandbox/guard/trusted/code/Wasm splits). Guard bands and sub-commits
   become separate live slots; 65536 headroom should be re-derived when
   P0.2 lands, and grow-or-fatal (§3.1 follow-on) is the durable answer.
   The counters/invariants here are designed to survive that change
   unchanged.
2. **Lock cost on the fetch hot path.** §3.7 trades a mutex per
   `in_regions` for correctness; if profiling under the perf batch
   objects, the replacement (epoch snapshot, per-CPU cache) must keep
   §3.2's invariants observable — counters are part of the diagnostics
   contract (R3 greps them), not an implementation detail.
3. **Fork inherits tombstones** (`agents-node/11` §7.5): harmless — slots
   are just empty intervals in the child's copy; no compaction needed
   for correctness, only for headroom, which §3.3 step 3 provides
   lazily.
4. **ANSI C / style:** `region_registry_full` exits while callers hold no
   other locks by construction (§3.7); verify no caller holds
   `g_imports_lock`/`g_threads_lock` across `add_region` at RC5 time —
   if one does, the unlock-before-exit in §3.4 must cover it or the call
   restructured. `exit` (not `_exit`) so stdio diagnostics flush.

## 8. References

- `agents-node/07-v8-jit-mmap.md` §0.4 (silent `MAX_REGIONS` 256
  exhaustion → fetch-126), §3 (registry anatomy + failure table),
  §5.1 (Registry v2 shape, dynamic array), §8 items 2/8 (300-commit
  regression, real-guest gates) — gates R1/R6 here.
- `agents-node/19-v8-sandbox.md` §2.1 (silent drop past cap), §4-I6
  (fetch "lottery"), §4-I9 (region-table row), §5-R7, §6.1-P0.2
  (dynamic tracker, "grow or fatal"), §8.5 (create/destroy churn) —
  the sandbox-scale counts behind §3.1 sizing.
- `agents-node/11-tls.md` §5.5 step 3 (`region_remove` prerequisite,
  fake-validity), §7.4 (120-region TLS estimate) — sizing input and
  the §3.5 pairing obligation for TLS teardown.
- `agents-next/42-worker-threads.md` §5.4/WK7, gate W5 (stack-region
  leak per thread) — gap G3 / gate R5.
- `agents-next/06-tpidr-tcb.md` §9.1 (cap risk coordinated with
  11-tls; closed here), `agents-next/22-dyld-state-queries.md` §2.3
  (the distinct image-registry tombstone — not this table),
  `agents-next/33-block-cache-decision.md` §6 (M5.2 `in_regions` perf
  work must preserve §3.2).
- `src/tl.c`: `MAX_REGIONS`/`Region`/`g_regions`/`g_regions_lock`,
  `add_region` (merge + loud fatal), `remove_region_range`
  (tombstone, split-at-cap branch), `in_regions` (binary search),
  call sites — segment load, guest stacks (`guest_thread_entry`
  teardown), guest `mmap`/`munmap` handlers in `host_call_dispatch`,
  fetch check in `run_interp`.
