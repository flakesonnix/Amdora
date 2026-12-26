# 30 — Perf spec: replace the linear `import_name_for_pc` scan with a pc-range precheck + fn-keyed hash table

| | |
|---|---|
| Agent | 30/50 — import-lookup performance spec |
| Owns | One replacement: the `g_imports[]` reverse lookup (host fn pointer → import name) used to dispatch out-of-guest calls. Design, semantics contract, and acceptance tests only — no code in this doc. |
| Parent plan | `agents-node/20-integration-plan.md` §3-M5 item 3 ("Hash lookups: `guest_sym_lookup` and `import_name_for_pc` are linear scans over up to 200k / 4k entries — hash by name and by fn-pointer, preserving first-match/dyld-order semantics"), acceptance at M5 end (`:274-275`) |
| Baseline note | `20-integration-plan` was written against `cb7819c` (its `:154` is today's function). The working tree at writing already carries uncommitted M5.1/M5.2/guest-hash changes; all `tl.c` line numbers below are that working tree. Re-check them before implementing — the import block is an active conflict zone. |
| Out of scope | `resolve_symbol`'s by-name scan (`tl.c:199`, load/`dlsym`-time only), `guest_sym_lookup` (already hashed in the working tree, `tl.c:163-196`), the `MAX_IMPORTS` cap itself (M1.4), per-import unique trampolines for the shared-stub aliasing hazard (M1.5/H3), and the M1.5 dispatch-ordering fix for guest+1 (see S4) |

**Decision in one paragraph:** keep `g_imports[]` as the single source of truth
(append-only, registration index is identity), and add two derived indexes
maintained at the two registration sites: (1) an open-addressing hash table
keyed by the canonical registered `fn`, storing `index+1` (0 = empty), sized
524288 slots for the 200000-entry cap; (2) an atomic `[lo,hi]` range over all
registered `fn` values, published under a seqlock-style epoch so the common
out-of-range PC can be rejected with no lock and no probe. Lookup order is
exact-`pc` first, then `pc-1` iff `pc` is odd — exactly today's two-call
sequence, folded into one function that returns name **and** canonical `fn`,
which also deletes the third linear scan (by name) on the tagged path. A
sorted-array + binary-search design was considered and rejected as the primary
index (decision matrix in §5); it remains the fallback if hash probing ever
measures pathological.

---

## 1. What exists today (verified in source)

| Fact | Evidence (working tree) |
|---|---|
| Import table: static array, cap 200000 (raised from the plan's 4096) | `MAX_IMPORTS 200000`, `g_imports[MAX_IMPORTS]`, `tl.c:143-144`; `Import{name, fn, warned}` at `:142` (24 B/entry ⇒ ~4.8 MB BSS) |
| Registration happens at exactly two sites, both inside `resolve_symbol` under `g_imports_lock` | guest-first resolution `tl.c:204`; host/`dlsym`/stub resolution `tl.c:238`. `grep g_nimports++` finds no other writers |
| `resolve_symbol` can run *during execution*, not only at load: the guest `dlsym` intercept calls it from `host_call_dispatch` | `tl.c:1172`. Registration is therefore concurrent with other guest threads sitting in `run_interp` — the index design must be thread-safe, not load-phase-only |
| Reverse lookup is a locked linear scan, first match wins | `import_name_for_pc`, `tl.c:242-249`: `in_regions(pc,1)` reject, then lock, then `(uint64_t)g_imports[i].fn == pc` for `i < g_nimports`, break on first |
| Call pattern in `run_interp`: gated, but still up to three scans per host call | `tl.c:1175-1192`: only when `!in_regions(cpu.pc,4)` (i.e. the current working tree no longer pays the scan on every guest fetch — at `cb7819c` it did, unconditionally). On an odd PC that misses, a second `import_name_for_pc(pc-1)` scan follows (`:1179`), and on a tagged hit a *third* scan re-derives `fn` by `strcmp` on the name (`:1183-1185`) |
| Entries are never mutated, reordered, or freed after append | `name` is `strdup`'d at registration and lives for the process; `fn` is written once; `warned` is initialised to 0 and never read or written again (grep: only `:204,:238`) |
| Many names legitimately share one `fn` | every unresolved import → the one shared `host_stub` (`tl.c:146,233-236`); remap aliases (`stat` → `stat$INODE64`, `:210-218`); host weak/IFUNC aliases via `dlsym`. First-match is therefore observable behaviour, not an implementation detail (see S1) |
| A distinct by-name hash already exists in-tree as the idiom to mirror | `g_guest_hash[262144]`, FNV-1a, linear probing, −1 empty, first-wins (`tl.c:163-196`) — with two deliberate deviations for the pc hash (§3.3) |

Cost today, per out-of-guest branch (every host libc entry, every bad jump):
mutex lock/unlock + up to `g_nimports` pointer compares (≤200000), ×2 on the
odd-miss path, ×3 with a `strcmp` scan on the tagged path. At Node scale
(host calls are the hot exit from the interpreter, not a rarity) this is the
M5.3 line item; at the cap it is also a latency cliff that appears only in
long sessions with many resolved imports.

## 2. Semantics contract (must be preserved bit-for-bit)

This is a performance change under the M5 acceptance rule ("M3/M4 outputs
byte-identical"). Each invariant below is current behaviour, stated so the
implementation can be diffed against it:

- **S1 — First-match aliasing.** If several registered names share one `fn`,
  dispatch uses the *earliest registered* name. Today that falls out of the
  `break` at `tl.c:246`. The hash must therefore store only the first index
  inserted for a key and never overwrite it. (This preserves, deliberately,
  the known wrong-name hazard for the shared `host_stub`, H3 in
  `agents-node/20` §2 — fixing that is M1.4/M1.5's per-import trampolines,
  not this spec. A perf change must not silently change which alias wins.)
- **S2 — Exact before tagged.** Lookup tries `pc`, then `pc-1` *iff* `pc&1`.
  Never `pc+1`, never `pc-2`, never a masked `pc&~1` probe beyond the S3 rule.
- **S3 — Canonical fn, never synthesised.** The `fn` handed to
  `host_call_dispatch` is the registered `g_imports[idx].fn`, in all cases:
  - exact hit, `pc` even: `fn == pc`;
  - exact hit, `pc` odd — a shared-cache function whose registered address
    legitimately has bit 0 set (`tl.c:1181-1182` comment): `fn == pc`, call
    it as-is, `tagged = false`. Do **not** strip bit 0;
  - tagged hit (`pc` odd, no exact entry, entry with `fn == pc-1`): call
    `fn == pc-1`, computed from the *entry*, not from `pc&~1` arithmetic
    (they coincide numerically here only because the hit key is `pc-1`;
    routing through the entry is what makes the odd-canonical case above
    correct and removes the by-name rescan).
  - S2+S3 together decide the collision case: if both `fn == pc` (odd
    canonical) and `fn == pc-1` are registered, exact wins. That is today's
    order (`:1176` before `:1179`) and must not flip.
- **S4 — `in_regions` guard preserved (ordering fix explicitly deferred).**
  Today `import_name_for_pc` returns NULL for any PC inside guest regions
  (`tl.c:243`), before scanning; guest-first registrations (`tl.c:204`,
  `fn` = guest address) are therefore in the table but unreachable by PC.
  This spec keeps that guard inside the new lookup so wrapper callers behave
  identically. `agents-node/20` M1.5.5 wants odd-PC matching *before* the
  region short-circuit so a `guest+1` bind bug is diagnosed instead of
  fetched as garbage; that is a behaviour change belonging to M1, and when it
  lands it is a one-line reorder inside the new `import_lookup_pc` plus its
  own fixture. This spec's structure (single lookup function) is chosen so
  that reorder touches exactly one place.
- **S5 — Borrowed-pointer stability.** The returned `name`/`fn` come from an
  append-only entry that outlives the lock; returning them after unlock is
  as safe as today (`tl.c:247-248` already does this). The new lookup returns
  a pointer to the `Import` entry (stable address in the static array) —
  never a pointer into a hash slot.
- **S6 — Miss is miss.** No entry (including `g_nimports == 0`, `pc == 0`,
  cap-overflow registrations that were returned but never recorded): lookup
  returns false; `run_interp` falls through to the existing nearest-import
  diagnostic and exit 126 (`tl.c:1193-1201`), unchanged.

## 3. Design

### 3.1 Registration: one helper, two call sites

All appends go through a single helper called with `g_imports_lock` held,
replacing the open-coded appends at `tl.c:204` and `tl.c:238`:

```c
/* lock held. Returns entry index, or -1 if table full (no state changed). */
static int import_register_locked(const char *name, void *fn);
```

It performs, in order: cap check → append (`strdup` name, `fn`, `warned=0`,
as today) → hash insert (§3.3, first-wins) → range/epoch publish (§3.2).
`resolve_symbol` keeps its by-name dedup scan (`tl.c:199`) and its
return-the-`fn`-even-when-full behaviour; only the two append bodies move.
Guard: `fn == NULL` is never registered (assert in debug builds) — every
current path already guarantees this (guest addresses are non-zero by
construction in `guest_sym_add`/`guest_sym_lookup`; host NULL becomes
`host_stub` at `:236`), and a NULL key would poison the range precheck.

### 3.2 Pc-range precheck (outer gate, lock-free)

```c
static _Atomic uint64_t g_import_pc_lo, g_import_pc_hi;   /* or __atomic_* on plain uint64_t, matching g_store_gen style at tl.c:135 */
static uint64_t g_import_epoch;                            /* seqlock: even = stable, odd = writer active */
```

- Writer (inside `import_register_locked`, lock already held): epoch → odd;
  `lo = min(lo, fn)`, `hi = max(hi, fn)` (atomic stores, relaxed);
  …append+hash…; epoch → even with release semantics (`__atomic_store_n`
  `__ATOMIC_RELEASE`, the one place ordering matters).
- Empty table sentinel: `lo = UINT64_MAX, hi = 0` — every PC is "outside".
- Reader fast path (in `import_lookup_pc`, before any lock):

```c
uint64_t e = __atomic_load_n(&g_import_epoch, __ATOMIC_ACQUIRE);
if (!(e & 1)) {
    uint64_t lo = ..., hi = ...;                 /* relaxed atomic loads */
    bool cand_in  = pc >= lo && pc <= hi;
    bool cand_tag = (pc & 1) && (pc-1 >= lo && pc-1 <= hi);
    if (!cand_in && !cand_tag &&
        __atomic_load_n(&g_import_epoch, __ATOMIC_ACQUIRE) == e)
        return false;                            /* stable miss, no lock */
}
pthread_mutex_lock(&g_imports_lock);             /* slow path: §3.3 */
```

Honest expectation-setting: the range spans *all* registered `fn`s, and the
table contains both host text (`0x7ff8…`-range shared cache/libSystem) and
guest-symbols entries (`tl.c:204`), plus `host_stub` in the `tl` binary — so
`[lo,hi]` will usually be wide and most guest PCs that reach the slow path
are "in range". The precheck then rejects mainly null/small/garbage and
PAC-tagged PCs (high bits set — `strip_pac` admits `a` unchanged when the
stripped form is not in guest regions, `tl.c` `strip_pac`), and saves the
lock+probe there. It is a 2-compare filter for the cold/bad-jump case, not
the main win; the hash (§3.3) is. Do not let the precheck's modesty block
the milestone, and do not strengthen it into a page bitmap — that complexity
buys nothing once the in-range path is O(1) (§5).

Soundness: the epoch re-read is what licenses the lock-free miss. Without
it, a PC registered concurrently by a guest thread's `dlsym` (`tl.c:1172`)
between the bounds load and the return could be falsely missed. With it, any
interleaved registration bumps the epoch odd→even and forces the locked
path. Writers are serialised by `g_imports_lock`, so epoch odd windows never
overlap.

### 3.3 Fn-keyed hash table (the exact index)

```c
#define IMPORT_PC_HASH_SIZE 524288            /* power of two; ≥ 2×MAX_IMPORTS */
_Static_assert((IMPORT_PC_HASH_SIZE/2) >= MAX_IMPORTS, "pc hash undersized for cap");
static uint32_t g_import_pc_hash[IMPORT_PC_HASH_SIZE];  /* stores idx+1; 0 = empty */
```

- **Size.** Fixed at compile time, no allocation, no grow/rehash path —
  sized so that even at the 200000 cap with all-distinct `fn`s the load
  factor is ≤ 0.39 (2 MiB BSS next to the ~4.8 MiB table; acceptable in this
  static-array codebase). If M1.4 later makes the table dynamic-capacity,
  this constant must scale with it — the static assert is the tripwire.
- **Empty marker.** `idx+1` with `0 = empty`, statically zero-initialised.
  Deliberate deviation from the guest-hash idiom (`−1` via lazy `0xFF`
  memset, `tl.c:165-181`): the pc table is read on the locked slow path
  only, but zero-init removes any lazy-init race with the lock-free reader
  and any "table not yet initialised" state to reason about.
- **Hash.** MurmurHash3 64-bit finaliser over the pointer value (host fns
  are 16-byte aligned, guest addrs 4-aligned: the low bits a naive
  `fn >> 4` hash would rely on are mostly zero and clusters of adjacent
  functions would collide):

```c
static uint64_t import_pc_hash64(uint64_t x){
    x ^= x >> 33; x *= 0xff51afd7ed558ccdULL;
    x ^= x >> 33; x *= 0xc4ceb9fe1a85ec53ULL;
    x ^= x >> 33; return x;
}
probe slot = (import_pc_hash64(key) + probe) & (IMPORT_PC_HASH_SIZE - 1);  /* linear probing */
```

  Keys are canonical registered `fn` values only. A tagged lookup probes
  `hash(pc)` then `hash(pc-1)` — two independent probes, tagged path only;
  bit 0 flipping the hash is expected and harmless.
- **Insert** (under lock, from `import_register_locked`): probe from
  `hash(fn)`; empty slot → store `idx+1`, done; slot whose entry's `fn`
  equals the new `fn` → alias: store nothing, keep earliest index (S1),
  optionally bump a suppressed-alias counter for the trace summary (§6).
- **Lookup** (under lock): probe from `hash(key)`; empty slot → miss;
  entry with `fn == key` → hit. Probe bound 1024 (mirroring the guest hash
  at `tl.c:177`): if exhausted, **fall back to the existing linear scan**
  under the same lock acquisition and bump a counter — never return a
  false miss because a probe cap ran out. (At load factor ≤0.39 with this
  finaliser, 1024-probe exhaustion should be unreachable; the fallback
  exists so a pathological key set degrades to today's behaviour, not to
  spurious 126s. The guest hash's silent `return 0` at its cap,
  `tl.c:183`, is the bug not to copy.)
- **No deletion, ever.** There is no unregister path in `tl` today (no
  `dlclose` of guest/host libs on this account), so no tombstones.
- **Overflow.** When `g_nimports == MAX_IMPORTS`, `import_register_locked`
  returns −1 and touches neither index; `resolve_symbol` still returns the
  bare `fn` exactly as today (`tl.c:204/:238` guards). Dispatch-by-PC then
  misses and exits 126, as today. Cap completeness stays M1.4's problem;
  this spec only promises not to make overflow worse.

### 3.4 Lookup API and `run_interp` rewrite

```c
typedef struct {
    const Import *imp;    /* stable entry pointer (S5) */
    void       *fn;       /* canonical registered fn (S3) */
    int         idx;      /* registration index (diagnostics/future warned-flag use) */
    bool        tagged;   /* true iff matched via pc-1 */
} ImportPcHit;

static bool import_lookup_pc(uint64_t pc, ImportPcHit *hit);

static const char *import_name_for_pc(uint64_t pc);   /* compat wrapper: lookup, return hit.imp->name or NULL */
```

`import_lookup_pc` order: (1) `in_regions(pc,1)` → miss (S4 — for the
`run_interp` caller this re-checks what its `!in_regions(cpu.pc,4)` gate
already found; it is one binary search on an already-cold path, kept so the
wrapper's contract for other callers, e.g. the destructor-name use in
`agents-node/12`, is unchanged); (2) range precheck (§3.2); (3) locked hash
probe of `pc`; (4) if `pc&1`, locked hash probe of `pc-1` with the S4 guard
re-applied to `pc-1` (guest-address entries stay unreachable, as today both
calls re-checked regions). Steps 3–4 share one lock acquisition.

`run_interp` (`tl.c:1175-1192`) collapses from three scans to one call;
the trace string on the tagged path is preserved verbatim (tests/log
tooling grep it):

```c
if (!in_regions(cpu.pc, 4)) {
    ImportPcHit hit;
    if (import_lookup_pc(cpu.pc, &hit)) {
        if (hit.tagged && g_trace_imports)
            fprintf(stderr, "tl-run: tagged host call pc=%#llx -> import %s (%p)\n",
                    (unsigned long long)cpu.pc, hit.imp->name, hit.fn);
        host_call_dispatch(hit.imp->name, hit.fn);
        continue;
    }
    /* nearest-import diagnostic (tl.c:1193-1199) and return 126: unchanged, cold path */
}
```

Note the exact-hit path previously set `imp_fn = (void*)cpu.pc` (`tl.c:1177`);
via S3 the entry's `fn` is the same value, now sourced from the table —
identical result, single source of truth.

## 4. What does not change

- `g_imports[]` layout, registration order, `resolve_symbol` resolution
  order and by-name dedup scan, `host_call_dispatch` signature and every
  intercept inside it.
- The nearest-import diagnostic linear scan (`tl.c:1196`): it runs once per
  crash/exit-126, never on a hot path. Replacing it is unwarranted churn;
  §5 notes the sorted-array design would have served it for free, which is
  recorded as that design's one real advantage.
- The `MAX_IMPORTS` cap and its silent-overflow behaviour (§3.3).
- `guest_sym_lookup` / guest hash: already landed in the working tree;
  this spec only mirrors its idiom.

## 5. Alternatives considered

| Design | Lookup cost | Insert cost | Thread-safety | Verdict |
|---|---|---|---|---|
| **Chosen: range precheck + fn hash** | ~2 compares (out-of-range) or lock + ~1–2 probes | O(1) amortised at append | Lock for exact path (existing mutex); seqlock'd lock-free miss | Best hot-path cost for both hit and miss; insert falls out of registration for free; mirrors in-tree guest-hash idiom |
| Sorted array + binary search (+ range precheck is then just the ends) | ~18 scattered compares at cap; range reject free | O(n) memmove per insert during load (200k appends ⇒ ~10¹⁰ B moved worst case), or deferred sort + unsorted-tail scan with rebuild-thrash risk from runtime `dlsym` registrations (`tl.c:1172`) | Snapshot publication needed for lock-free reads | Rejected as primary: load-time insertion pathology and worse hit cost. Its one genuine advantage — `nearest_import` diagnostic becomes O(log n) — is worthless on a once-per-crash path |
| Range precheck only (no index) | O(1) reject outside `[lo,hi]`; full linear scan inside | O(1) | As §3.2 | Rejected alone: §3.2 shows the range will usually cover guest PCs, leaving the scan (the actual M5.3 cost) in place for every host call |
| Page-granular bitmap over `[lo,hi]` | O(1) reject for PCs in unpopulated pages | Bit-set at append | Lock-free reads need publication care | Rejected: strictly more machinery than the hash to answer a question the hash answers exactly; `[lo,hi]` spans host+guest+tl-binary ranges, bitmap would be mostly noise |

If post-implementation profiling (M5 measurement protocol, §6) shows the
remaining per-host-call mutex acquisition — not probing — dominating, the
follow-up is publishing an immutable hash snapshot (build-on-grow,
atomic pointer swap, leak-the-old-table: rebuilds are load-phase events and
the process is short-lived). That is a phase-2 optimisation gated on
measurement, deliberately not built speculatively here; the API in §3.4
does not change when it lands.

## 6. Acceptance tests and measurement

Fixtures follow the existing pattern: a `.c` file in `tests-src/` is
compiled `-target arm64-apple-macosx13.0` into `testdata/` by the Makefile
build loop, and `make test` must stay green throughout (M5 acceptance,
`agents-node/20:274-275`: MIPS table before/after, M3/M4 outputs
byte-identical).

1. **Tagged-pointer dispatch (new fixture `tests-src/import_tagged.c`).**
   Guest takes a libc function pointer (e.g. `strlen`), adds 1 through a
   `volatile uintptr_t` (to survive optimisation), and calls through it.
   Expect: identical return/output to the untagged call, and with
   `TL_TRACE_IMPORTS=1` the preserved trace line
   `tagged host call pc=… -> import strlen (0x…6)` where the shown `fn`
   ends in the even digit. This exercises S2/S3 case 3 end-to-end through
   the `ldr/br` stub shape the interpreter actually sees. (S3's
   odd-canonical exact case cannot be synthesised from a guest — host
   `dlsym` addresses are even — and is covered by construction: exact
   probe is structurally first. State this in the test comment rather than
   pretending coverage.)
2. **Alias first-wins (extends the tagged fixture or a sibling).** Guest
   `dlsym`s two names resolving to the same host `fn` (the in-tree remap
   gives a pair: `stat` and `stat$INODE64`, `tl.c:210`), calls through the
   second pointer, and the `TL_TRACE_IMPORTS` log shows dispatch under the
   *first-registered* name — identical before and after the change (capture
   the golden trace pre-change). Guards S1 against a hash-insert-overwrite
   regression.
3. **Existing suite.** `make test` green; hello/fib/args/malloc/thread
   outputs byte-identical, ×3 runs, exit codes unchanged (M5 conventions in
   `agents-node/20` §3 preamble). The thread fixture is the concurrent-
   registration smoke test for §3.2's epoch logic.
4. **Probe integrity (debug counters, `TL_TRACE_IMPORTS` summary only).**
   Track max probe length, probe-cap fallbacks (§3.3), suppressed-alias
   inserts, and precheck lock-free-miss count; print one summary line at
   exit when tracing imports. Acceptance: max probe ≪ 1024 and zero
   fallbacks across the suite and the Node runs below — a fallback firing
   is a finding to investigate, not a silent pass.
5. **Speed, per M5 protocol.** `loop.c` calibration guest (M0 deliverable in
   the plan): 200M steps, no trace, before/after MIPS recorded; plus a
   host-call-heavy guest (the fixtures above in a loop, or `node
   --version` once M3 gates) wall-timed ×3 median. Required outcome: no
   regression >5% on pure-guest `loop.c` MIPS (lookup is off that path),
   and a measurable improvement on the host-call-heavy measurement that
   grows with `g_nimports` — the linear scan's cost is the thing being
   removed, so the report must state `g_nimports` at measurement time
   (the M0 cap-audit number), not just a MIPS delta at whatever population
   the fixture happened to reach.
6. **Exit-126 path unchanged.** A bad-jump guest (existing suite covers via
   its expected-failure cases) still prints the nearest-import diagnostic
   with the same nearest name — guards §4's do-not-touch list.

## 7. Risks and sequencing

| # | Risk | Mitigation |
|---|---|---|
| R1 | First-wins broken by hash insert overwriting an alias slot (S1) — subtle dispatch-name change, worst on the shared `host_stub` | Insert-never-overwrites (§3.3); alias fixture (§6.2) against a pre-change golden trace |
| R2 | Tagged/odd-canonical confusion (S3): stripping bit 0 from an odd canonical fn, or probing `pc&~1` instead of `pc-1` | Case table in §2 is the spec; code review checks probe order; tagged fixture (§6.1); odd-canonical case is exact-probe-first by construction |
| R3 | Seqlock bug in the range precheck (§3.2): false lock-free miss for a concurrently registered import via guest `dlsym` | Epoch re-read after bounds load; any odd/mismatched epoch falls to the locked path; writer serialised by the existing mutex. The precheck is an optimisation over a correct locked path, never the only path |
| R4 | Probe-cap exhaustion silently missing a real import (the guest hash's `return 0` pattern) | Linear-scan fallback under the same lock + counter (§3.3, §6.4) |
| R5 | Working-tree churn: parallel M5 work (regions, guest hash) is uncommitted and adjacent (`tl.c:141-249`) | Implement on top of the current tree, re-verify line numbers and the two registration sites by grep at implementation time; keep the diff confined to the imports block + the `run_interp` gate |
| R6 | `MAX_IMPORTS` raised/lowered later, invalidating the fixed hash size | `_Static_assert` (§3.3) fails the build loudly instead of degrading |

Sequencing within M5: after M5.1 (`sigsetjmp` fast path) and M5.2
(`in_regions` O(1)-ish) — both already present in the working tree — and
independent of the block-cache decision (`agents-next/33`): the hash is
wanted under either outcome, since a block cache's host-exit path still
dispatches by PC. It does not gate M3/M4 correctness work; it gates honest
M6 wall-time projections.
