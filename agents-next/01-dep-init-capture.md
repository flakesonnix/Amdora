# 01 — Dep initializer capture post-bind, per-image records, topological exactly-once execution

| | |
|---|---|
| Agent | 01/50 — dep-init capture (`agents-next`) |
| Owns | When `__mod_init_func` targets are read for every non-system guest dep (and, uniformly, the main image), how those targets are stored per image, the cross-image execution order, and the exactly-once guarantee |
| Inputs | `agents-node/02-dep-initializers.md` (the decision this spec makes implementable: §1.1 DFS post-order, §1.3 safe-capture table, §4 required changes 1–6); current loader in `src/tl.c` (§1 below) |
| Output | One capture function called only after a dep's binds succeed, per-image `TlInitRecord` lists owned by a dep-image registry, a recorded dependency graph, DFS-post-order execution from the main image, loud caps, named diagnostics |
| Status | **Not implemented as specified.** A partial, uncommitted working-tree change moves capture after binds but keeps bare-address lists, reverse-BFS order, and silent truncation (§1.1). This spec is normative for either baseline: discarding or keeping that diff leads to the same required end state |

**Decision in one paragraph:** delete every flat initializer list
(`g_dep_inits[512]`, `LoaderSnap.inits[256]`, the local `inits[512]` in
`run_mode`). Introduce a small registry of guest images (index 0 = main,
then deps in `dep_phase1` order) where each image owns an immutable,
post-bind-captured record list `{image_id, kind, seq, target}` and its
outgoing dependency edges. Capture happens in exactly one function,
called from `dep_phase2` only after that dep's `apply_image_binds()`
returns success (and from `run_mode` after the main image's binds, the
same function, the same passes). Execution is a depth-first post-order
walk from the main image over the recorded edges — dependencies first,
each image once, main last — replacing both BFS collection order and the
working tree's reverse-BFS. Mapping/binding order does not change; only
capture timing, storage, and execution order do.

---

## 1. Verified baseline (`src/tl.c`, working tree at time of writing)

`agents-node/02` cites line numbers from an older tree (`dep_phase1`
`:2076`). The current tree differs; the table below is the ground truth
an implementer should code against. Two baselines exist and both are
broken in the ways this spec fixes:

### 1.1 Committed HEAD vs. uncommitted working tree

| Aspect | Committed HEAD (per `agents-node/02` §2, `git diff`) | Working tree (verified) |
|---|---|---|
| Dep `__mod_init_func` capture | In `dep_phase1`, **before** that dep's binds. Classic: preferred vmaddr without slide. Chained: packed fixup bits taken as a pointer — the load-bearing bug (02 §2.2) | Moved into `dep_phase2` (`:2540-2552`) after `apply_image_binds()` succeeds — timing fixed, everything else not |
| Storage | Flat `g_dep_inits[512]` bare `uint64_t` (`:321`), no image/kind/index | Per-snap `LoaderSnap.inits[256]` bare `uint64_t` (`:2489`), still no image/kind/index on the record itself; image identity exists only transiently as snap array position |
| Cross-image order | BFS discovery order, then main | Reverse BFS (`:2641-2644`, comment "dependencies-first: reverse load order") — wrong on diamonds/deeper graphs (§5.1) |
| Per-image pass order | Interleaved by section scan | Still interleaved by section scan (`:2542-2552`, `:2707-2717`) |
| Caps | 512 global, silent | 256 per snap + 512 global + `dep_snaps[64]` (excess snaps **freed unbound**, `:2632`), all silent |
| Failure diagnostics | Bare address (`:2723` equivalent) | Unchanged: bare address only |

The uncommitted diff is **not** a substitute for this spec: it fixes
capture timing for deps and nothing else (no records, no graph, no
topological order, no exactly-once state, caps still silent). If the
implementer starts from HEAD instead, the same end state applies;
`dep_phase1` then also loses its capture block. Either way there must
be exactly **one** capture site after the change (§7 acceptance gate).

### 1.2 Code points this spec touches

| Site | Current behaviour | Disposition |
|---|---|---|
| `g_dep_inits[512]` / `g_ndep_inits` (`:321`) | Flat dep targets | **Delete** |
| `LoaderSnap.inits[256]`, `ninits` (`:2489-2490`, zeroed in `snap_save` `:2503`) | Per-dep bare targets in the globals snapshot | **Delete** fields; init facts move to the registry (§3) — a snap is loader-global state, not image state |
| `dep_phase1` (`:2518-2532`) | `load_file` + `map_guest` + `register_exports_current` + snap save; bumps `g_dep_images_count` (`:2527`) | Unchanged except: caller registers a `TlInitImage` for the successful snap (§5) |
| `dep_phase2` (`:2533-2557`) | `apply_image_binds`, `scan_tlv_image`, (WT) inline capture | Capture block replaced by one call to `capture_image_inits` (§4); return becomes tri-state (§4.4) |
| `load_guest_deps` (`:2607-2650`) | BFS queue (`DepItem{install,loader_dir}` `:2610`), dual-purpose `loaded[128]` dedup (`:2613`, `:2619-2628`), `dep_snaps[64]`, phase-2 loop ignoring returns (`:2640`), reverse-BFS copy (`:2641-2644`) | Queue gains `parent_id`; dedup becomes registry realpath lookup seeded with main; snaps become registry-held; phase-2 failures abort the load; reverse-BFS deleted (§5–§6) |
| `run_mode` init build (`:2702-2718`) | Copies `g_dep_inits`, then reads main sections inline (correctly post-bind, `:2665` precedes it) into local `inits[512]`, all caps silent | Deleted; main captured by the same function (§4.3), execution driven by the topo walk (§6) |
| Execution loop (`:2719-2725`) | Per entry: save `Cpu`, `pc=target`, `x30=0`, `run_interp()`, restore; fatal names address only | Semantics preserved (saved-CPU shape, `x30=0`, abort-on-first-failure); driven per image/record with named diagnostics (§6.3) |
| `map_guest` (`:579`) | `g_routines_init_pref += g_slide` | Unchanged; `LC_ROUTINES_64` is slide-safe at any capture time, still captured in the unified pass |
| `load_file` lib cap (`:385`, `g_libs[32]` `:159`) | 33rd+ `LC_*_DYLIB` silently dropped → missing edges/inits | Loud fatal (§8) |

---

## 2. Invariants (testable)

1. **Post-bind capture.** No `S_MOD_INIT_FUNC_POINTERS` slot is read
   until that image's `apply_image_binds()` has returned success —
   chained images fully rewritten by `apply_chained` (`:473`), classic
   rebase/bind streams applied (`apply_bind_stream`, `:429`). Pre-bind
   slot contents (preferred vmaddr or chained bits) never reach a
   record, a debug dump, or `cpu.pc`.
2. **One capture site, one capture per image.** All three kinds
   (`LC_ROUTINES_64`, `__mod_init_func`, `__init_offsets`) are captured
   by a single function per image, at a single point in that image's
   load sequence, exactly once (state-guarded, §4.1). Uniformity is
   deliberate: `LC_ROUTINES`/`__init_offsets` are slide-safe anywhere,
   so including them costs nothing and removes the second, divergent
   capture path the main image has today.
3. **Bind-everything-then-initialize (unchanged phasing).** Every dep's
   phase-2 binds and the main image's binds complete before *any*
   initializer executes. Capture is per image (right after its own
   binds); execution is after *all* captures. Never "fix" order by
   running an image's inits inside its phase 2 (02 §3.1 hazard 2).
4. **Snapshot immutability.** Records hold scalar targets copied at
   capture time. Execution never re-reads a slot or section, so a
   constructor overwriting a later image's slot cannot change what
   runs, and execution needs no `LoaderSnap` globals swapping.
5. **Dependencies-first, exactly once.** Execution order is DFS
   post-order from main over recorded edges (§6): every registered
   image's records run contiguously, after all its (transitive)
   dependencies' records, exactly once — diamonds, self-links,
   cycles, and dep→main back-edges included. Main runs last.
6. **No silent truncation.** No fixed cap silently drops a record,
   image, edge, or load command. Dynamic arrays grow; allocation
   failure or a §8 hard limit is a named load fatal (exit 126 path),
   before any initializer runs.
7. **Named failure.** Every capture, validation, or execution failure
   names the image (realpath), kind, and sequence index. A bare
   address is never the whole diagnostic again.

## 3. Data structures

Add near `LoaderSnap` (`:2480`). Names are chosen not to collide with
the `TlImage` registry specified in `agents-next/22` §2.2; see §10.1
for the merge rule (image **indices** must agree either way: 0 = main,
deps in `dep_phase1` order).

```c
/* kind values double as dyld pass order within an image (02 §1.2) */
#define TL_INIT_ROUTINES   0   /* LC_ROUTINES_64 init_address         */
#define TL_INIT_MOD_INIT   1   /* S_MOD_INIT_FUNC_POINTERS slots      */
#define TL_INIT_OFFSETS    2   /* S_INIT_FUNC_OFFSETS entries         */

typedef struct {
    int      image_id;   /* owning TlInitImage                     */
    int      kind;       /* TL_INIT_*                              */
    uint32_t seq;        /* 0..n-1 within image, capture order ==
                            execution order (kind passes, §4.2)  */
    uint64_t target;     /* canonical runtime target (strip_pac'd) */
    uint64_t raw;        /* value as read post-bind (diagnostics)  */
    uint64_t slot;       /* guest VA of the slot read; 0 for ROUTINES */
} TlInitRecord;

#define TLIMG_UNBOUND 0        /* mapped + exports registered, binds pending */
#define TLIMG_CAPTURED 1       /* binds applied, records complete            */

typedef struct {
    int      id;               /* registry index; 0 = main executable       */
    char    *realpath;         /* identity key, strdup'd (see §5.2)         */
    char    *install_name;     /* queue install string; path for main       */
    uint64_t image_actual;     /* harvest at map time (diagnostics / 22)    */
    uint64_t slide;
    /* load commands naming this image's non-system deps, in file order,
       copied from the dep's LoaderSnap delta while it is current (§5.3) */
    char   **libs; int nlibs;
    TlInitRecord *inits; int ninits, inits_cap;   /* owned, immutable post-capture */
    int     *deps; int ndeps, deps_cap;            /* outgoing edges, command order, deduped */
    LoaderSnap *snap;          /* owned until phase-2 capture, then freed + NULL */
    int      captured;         /* §4 state guard */
    int      initialized;      /* exactly-once execution flag (§6.3) */
    int      dfs;              /* 0 unvisited / 1 in-stack / 2 done    */
    int      null_slots_skipped;
} TlInitImage;

static TlInitImage *g_init_images; static int g_ninit_images, g_init_images_cap;
#define TL_INIT_MAIN_ID 0
```

Helpers (all `static`, loader-phase only, no locking — the loader runs
single-threaded before first guest instruction; a future runtime
`dlopen` path must serialize on the same single-threaded assumption
that already governs the `LoaderSnap` globals):

- `tl_init_image_register(realpath, install_name)` → id or −1 (append;
  harvest `image_actual`/`slide` from current globals while current).
- `tl_init_image_by_realpath(const char *rp)` → id or −1, linear scan
  (≤ hundreds of images; same justification as 22 §3.2 scans).
- `tl_init_image_add_edge(parent_id, child_id)` → append child to
  parent's `deps` unless present (first occurrence wins, preserving
  load-command order); self-edge stored as-is (DFS handles it, §6.1).
- `tl_init_record_append(img, kind, target, raw, slot)` → grow-by-
  doubling `realloc`; failure prints image name + returns −1. Sets
  `seq = img->ninits` at append time so capture order *is* seq order.

Lifetimes: `realpath`, `install_name`, `libs[]` strings, `inits[]`,
`deps[]` are process-lifetime (never freed) — same leak-by-policy as
`LoaderSnap.file` buffers today. `snap` is the one owned-then-freed
pointer: freed by `load_guest_deps` immediately after that image's
successful phase 2 (records are scalars; nothing references snap
memory). `g_dep_images_count` (`:2527`) is left incrementing as today
for `_dyld_image_count` until `agents-next/22` retires it; debug-build
assert `g_ninit_images - 1 == g_dep_images_count` after dep loading.

## 4. Capture: the single post-bind function

### 4.1 Signature, call sites, preconditions

```c
/* Returns 0 on success (image now TLIMG_CAPTURED), -1 on fatal.
   PRECONDITION: loader globals describe THIS image (post snap_restore),
   and this image's apply_image_binds() has just returned 0 in the
   same restored window. Callers must not call it any other way. */
static int capture_image_inits(TlInitImage *img);
```

Exactly two call sites:

1. `dep_phase2` — after `snap_restore(ds)`, `ok = (apply_image_binds()==0)`,
   existing `scan_tlv_image()` retained in place (order vs. capture is
   immaterial; both only read the bound image). On `ok`, capture; on
   bind failure, **do not capture** — empty records + aborted load,
   never stale pre-bind values. Then `snap_restore(&main_snap)` as today.
2. `run_mode` — for the main image after `apply_image_binds(main)`
   succeeds (`:2665`) and `scan_tlv_image()` (`:2666`), before the
   guest stack is built. Same function, same passes: the main image's
   currently-correct post-bind timing becomes the uniform rule, and
   its inline build block (`:2702-2717`) is deleted.

State guard: on entry, `img->captured` must be 0 and `img->ninits`
must be 0; otherwise this is an internal logic error → `fprintf`
("internal: double capture for %s") and return −1. On success set
`img->captured = 1` **before** returning (and only then). A second
call can therefore never append duplicates even if a future caller
errs.

### 4.2 The three passes (dyld kind-pass order, 02 §1.2)

Capture appends in this pass order regardless of section addresses;
within a pass, sections in `g_sections` order (segment order, then
section order as appended by `load_file`, `:367`), entries in array
order. This replaces today's interleaved single scan (`:2542`,
`:2708`) — observable only for an image carrying both section kinds,
where it now matches dyld.

```c
static int capture_image_inits(TlInitImage *img){
    if(img->captured || img->ninits) fatal_internal_double_capture(img);
    /* Pass 1 — LC_ROUTINES_64: already slid by map_guest (:579). */
    if(g_routines_init_pref){
        uint64_t t = strip_pac(g_routines_init_pref);
        if(append(img, TL_INIT_ROUTINES, t, raw=g_routines_init_pref, slot=0)) return -1;
    }
    /* Pass 2 — __mod_init_func: THE post-bind read. */
    for(si in 0..g_nsections)
      if((sec->flags & SECTION_TYPE) == S_MOD_INIT_FUNC_POINTERS){
        if(sec->size % 8) return fatal_malformed(img, sec);      /* §8 */
        for(i in 0..sec->size/8){
            uint64_t slot = sec->addr + g_slide + i*8;
            if(!mem_ok(slot,8)) return fatal_unreadable(img, sec, i, slot);
            uint64_t raw = rd_mem(slot,8);          /* :127, bounds-checked */
            if(!raw){ img->null_slots_skipped++; continue; }   /* existing skip */
            if(append(img, TL_INIT_MOD_INIT, strip_pac(raw), raw, slot)) return -1;
        }
      }
    /* Pass 3 — __init_offsets: slide-invariant, still read here for uniformity. */
    for(si in 0..g_nsections)
      if((sec->flags & SECTION_TYPE) == S_INIT_FUNC_OFFSETS){
        if(sec->size % 4) return fatal_malformed(img, sec);
        for(i in 0..sec->size/4){
            uint64_t slot = sec->addr + g_slide + i*4;
            if(!mem_ok(slot,4)) return fatal_unreadable(img, sec, i, slot);
            uint32_t off = (uint32_t)rd_mem(slot,4);
            if(g_image_actual > UINT64_MAX - off) return fatal_malformed(img, sec);
            uint64_t t = g_image_actual + off;    /* this image's own base */
            if(append(img, TL_INIT_OFFSETS, t, raw=off, slot=slot)) return -1;
        }
      }
    /* validate (§4.3), debug dump (§6.4), then: */
    img->captured = 1;
    return 0;
}
```

Notes an implementer must not improvise away:

- `g_image_actual`/`g_slide` are the *dep's own* because capture runs
  inside the `snap_restore(ds)` window — the same reason the working
  tree's phase-2 capture works. Capturing after `snap_restore(&main_snap)`
  would bake in main's base; the precondition comment exists to
  prevent exactly that refactor.
- `rd_mem`/`mem_ok` replace today's raw `(uint64_t*)(sec->addr+g_slide)`
  dereferences (`:2546`, `:2549`). After `apply_image_binds` the segments
  are back at `initprot` (`:2477`) but remain readable; `mem_ok` first
  turns a corrupt section address into a named fatal instead of a host
  SIGSEGV with no image context.
- `strip_pac` (`:288`) is the canonicalisation branch targets already
  get at execution (`cpu.pc=strip_pac(...)` passim): it strips high
  PAC bits only when the stripped address is in a guest region, and
  leaves host-import addresses untouched. Apply it at capture so the
  stored `target` is what will be jumped to; keep `raw` for forensics.
- Null `__mod_init_func` slots are skipped and counted (today's
  `if(arr[i])` behaviour) — linkers pad; a null is not a constructor.
  `__init_offsets` entries are **not** skipped on 0 (parity with
  today; a 0 offset targets the image header and will die loudly,
  now named, at validation/execution).

### 4.3 Target validation at capture (the chained-garbage net)

Timing (§4.1) is the fix; validation is the net that catches any
remaining path that reads early or a corrupt image:

```c
runnable(t) := t != 0 && (in_regions(t,1) || import_name_for_pc(t))
```

(`import_name_for_pc`, `:252`: non-NULL only for a cached host import
address — a `__mod_init_func` slot bound to a host function or
`host_stub` is legitimate and executes via the interpreter's import
dispatch exactly as main-image slots do today.)

- `TL_INIT_ROUTINES` and `TL_INIT_OFFSETS` targets belong to the
  image itself: require `in_regions(t,1)`; else fatal.
- `TL_INIT_MOD_INIT` targets: require `runnable(t)` — own image,
  sibling dep, main, or host import all pass; packed chained bits
  and unslid preferred vmaddrs (the pre-bind garbage class) fail
  both tests in practice.

Fatal format (capture-time, load aborts before any init runs):

```text
tl-run: initializer capture failed for <realpath>: kind=<mod_init|offsets|routines> seq=<n> slot=<#llx> raw=<#llx> target=<#llx> not in guest regions or host imports (captured after binds? image corrupt?)
```

Return −1 propagates (§4.4); execution never starts with a poisoned
record. Validation is O(1)-ish (`in_regions` is binary search, `:111`)
and runs once per record.

### 4.4 Failure propagation plumbing

- `dep_phase2` returns `0` success / `-1` failure (bind, capture, or
  validation). The working tree's `int ok` + ignored return (`:2640`)
  is replaced: `load_guest_deps` checks every phase 2 and on first
  failure stops, frees remaining snaps, and returns −1.
- `load_guest_deps` signature changes `void → int`. Sole caller
  `run_mode` (`:2664`): `if(load_guest_deps(path) < 0) return 126;`
  — before main binds, before any initializer.
- Main-image capture failure in `run_mode` likewise `return 126`
  before stack build/execution.
- No partial execution: a load that fails capture for image 40 runs
  zero initializers, including images 1–39 already captured. (Dyld
  would not have started either: fixup failure is fatal pre-init.)

## 5. Graph construction in `load_guest_deps`

Mapping/binding stay BFS exactly as today (queue, `dep_phase1` per
dequeue, phase 2 after the queue drains). Only identity, bookkeeping,
and edges change.

### 5.1 Queue items carry their parent

```c
typedef struct { char *install; char *loader_dir; int parent_id; } DepItem;
#define PUSH_DEP(inst, ldir, parent) ...
```

Seed: `PUSH_DEP(g_libs[i], exec_dir, TL_INIT_MAIN_ID)` for non-system
main libs (`:2616` unchanged filter). Children: parent = the dep
image id whose snap listed them (`:2636` loop, parent_id = that dep).
`parent_id` is what `loaded[128]` could never express.

### 5.2 Identity = resolved realpath; main is pre-seeded

Replace `loaded[]` (install strings **and** candidate paths interleaved
in one 128-cap array, `:2613`/`:2621`/`:2628`) with registry lookup:

1. Create the main `TlInitImage` in `run_mode` **before**
   `load_guest_deps`, with `realpath = g_guest_exec_path` (already the
   `realpath(path)` result, `:2660`) and `install_name = path`.
   Copy main's lib list (non-system filter applied at enqueue, as
   today) into image 0's `libs` while main globals are current.
2. Per dequeue: resolve `cand = find_guest_lib(...)` as today, then
   `rp = realpath(cand)` (already done at `:2623`; if `realpath`
   fails, fall back to `cand` itself as the key — file vanished or
   unresolvable spelling, still a stable string).
3. `hit = tl_init_image_by_realpath(rp)`:
   - **Hit** (includes main itself — an upward/cyclic link back to
     the executable, or the same file under a different install name
     or symlink spelling): `add_edge(parent_id, hit)`, free `cand`,
     `continue`. No reload, no re-queue of its children (already
     enqueued when first registered). This closes 02 §2.3's
     main-as-dep double-run path: main is now in the dedup set from
     the start, at one address, with one record list.
   - **Miss**: `dep_phase1(cand)`; on success register the image
     (realpath key `rp`, install name = queue item's `install`),
     store snap in `img->snap`, `add_edge(parent_id, img->id)`, then
     enqueue its children (§5.3). On `dep_phase1` failure or
     `cand == NULL`: today's `continue`, plus a `TL_DEBUG_INITS`
     line naming install + parent path; no image, no edge (an absent
     dep contributes no inits — §8).

Behaviour change to note: identity is realpath only. Two parents
listing the same install name that resolves (via different
`@loader_path` dirs) to **different** files now load both images
(today's install-string dedup would drop the second). That matches
dyld's per-loader resolution; flat export binding remains first-wins
in load order, unchanged.

### 5.3 Per-image lib lists are harvested while the image is current

Today the child enqueue reads the delta `ds->libs[before_libs..ds->nlibs)`
(`:2629`, `:2636`) — correct only because `snap_restore` truncates
`g_libs` back to the parent's count between deps. Keep the delta
computation, but at registration time **copy** that slice (strdup each
name, non-system filter applied later at enqueue as today) into
`img->libs`. Edge building then depends on the image's own list, not on
global restore timing, and survives the snap being freed in phase 2.

### 5.4 Phase 2 loop and snap disposal

```c
for(id = 1; id < g_ninit_images; id++){
    TlInitImage *img = &g_init_images[id];
    int rc = dep_phase2(img);              /* binds + capture_image_inits */
    free(img->snap); img->snap = NULL;
    if(rc < 0) return -1;                  /* §4.4: abort whole load */
}
```

`dep_snaps[64]` and its overflow-free (`:2632`) disappear: the registry
is dynamic, so image 65+ are bound and captured like any other (the
silent unbound-image class is deleted, not capped). Delete the
reverse-BFS copy (`:2641-2644`) entirely — execution order is computed
in §6 from edges, never from array positions.

## 6. Topological execution, exactly once

### 6.1 DFS post-order from main

```c
static int *g_topo; static int g_ntopo;   /* built once per load */
static void topo_visit(int id){
    TlInitImage *img = &g_init_images[id];
    img->dfs = 1;
    for(k = 0; k < img->ndeps; k++){
        int c = img->deps[k];
        if(g_init_images[c].dfs == 0) topo_visit(c);
        else if(g_init_images[c].dfs == 1)
            DEBUG("init-order: back-edge %s -> %s ignored (cycle)", path(img), path(c));
        /* dfs==2: diamond — already emitted, skip */
    }
    img->dfs = 2;
    g_topo[g_ntopo++] = id;
}
```

Called once as `topo_visit(TL_INIT_MAIN_ID)` after main capture
(§4.1 site 2), with `g_topo` sized `g_ninit_images`. Properties by
construction: dependencies emitted before dependents (post-order);
shared deps emitted once at first encounter (diamond-safe); cycle
back-edges ignored (the in-stack ancestor emits when its own visit
completes — for a back-edge to main, main still emits last); edges
walked in load-command order (first-listed dep subtree first), which
is dyld's order (02 §1.1). Recursion depth ≤ number of images (chain
length); at the ~40-image nominal closure (hard cap §8) a C recursion
is fine — no iterative rewrite needed.

Post-conditions asserted (fatal, named, if violated — they indicate a
graph-construction bug, and silently guessing an order would hide it):

- `g_topo[g_ntopo-1] == TL_INIT_MAIN_ID`;
- every registered image appears exactly once: `g_ntopo == g_ninit_images`
  (unreachable registered dep ⇒ lost edge ⇒ fatal naming it).

Worked example (02 §1.1): `main→A→{C→E, D}`, `main→B→D`, `main→D`
produces `E C D A B main` — note `D` before both dependents, `B`
before `A` even though `B` was discovered second, and main last.
Reverse-BFS on the same graph emits `D C B A`, which happens to be
dependencies-first here but fails in general (e.g. `main→A→C`,
`main→B→E`, `E→C`: BFS `A B C E`, reverse `E C B A` runs `E` before
its dependency `C`).

### 6.2 Execution entry point (generic root)

```c
/* Run one image's records iff not yet initialized. 0 ok, 126-class
   fatal on failure (process is aborting the run; see §6.3). */
static int run_image_inits(TlInitImage *img);
static int run_initializers_from(int root_id);  /* DFS + run_image_inits */
```

`run_initializers_from(TL_INIT_MAIN_ID)` is the load-time call. The
generic-root shape is mandated because the future guest-`dlopen`
intercept (agents-next/22 §5.1) must load → bind → capture its image,
then initialize its subtree dependencies-first with the same code —
and its exactly-once check is `run_image_inits`'s flag, not a re-walk
of records. The topo array/`dfs` fields are rebuilt per root walk
(future dlopen re-walks only its subtree; images already `initialized`
are skipped by the flag even though the walk visits them).

### 6.3 Per-image execution (semantics preserved from `:2719-2725`)

```c
static int run_image_inits(TlInitImage *img){
    if(img->initialized) return 0;                    /* exactly-once */
    if(!img->captured){ fprintf(...not captured...); return -1; }
    img->initialized = 1;        /* set BEFORE running: a re-entrant
                                    attempt (future dlopen, nested
                                    dispatch) sees it as done */
    for(r = 0; r < img->ninits; r++){
        TlInitRecord *rec = &img->inits[r];
        if(!runnable(rec->target)){ named_fatal(...); return -1; }
        Cpu saved; memcpy(&saved,&cpu,sizeof(cpu));
        cpu.pc = rec->target; cpu.x[30] = 0;
        int irc = run_interp();
        if(irc < 0 || cpu.pc != 0){
            fprintf(stderr,
              "tl-run: initializer failed for %s kind=%s seq=%u target=%#llx rc=%d\n",
              img->realpath, kind_name(rec->kind), rec->seq,
              (unsigned long long)rec->target, irc);
            return irc >= 0 ? 126 : irc;      /* today's policy (:2723) */
        }
        memcpy(&cpu,&saved,sizeof(cpu));      /* guest memory persists,
                                                 register damage does not */
    }
    return 0;
}
```

Unchanged contract (02 §2.3): each initializer inherits the saved
main-entry CPU state (`x0=argc, x1=argv, x2=envp, x3=apple, sp0`),
`x30=0` return sentinel, full restore on success; first failure aborts
the whole run — later images and the `LC_MAIN` entry never execute —
and `run_mode` returns the failure code instead of falling through to
`run_interp()` at the entry point. Do not drain atexit/TLV destructors
on this path (today's success-only drain at `:2727` stays success-only).

### 6.4 Diagnostics (`TL_DEBUG_INITS`)

- Capture: per image, one line —
  `DEBUG capture <path>: routines=<0|1> mod_init=<n> offsets=<n> null_skipped=<n>`.
- Order: after topo sort, before execution, the full plan in execution
  order — `DEBUG init-order[k] <path> kind=<name> seq=<n> target=<#llx>`.
  (Today's dump prints flat addresses against main's slide only,
  `:2718`; per-image paths replace it.)
- Skip/edge events: back-edge lines (§6.1), unresolved-dep line (§5.2),
  exactly-once skip line in `run_image_inits` when the flag fires.

## 7. Migration checklist (ordered, smallest diff)

1. Add §3 structs/helpers + `runnable()`; delete `g_dep_inits` decl
   (`:321`). Build-breaks are expected until steps 2–5 land; land as
   one commit-sized change.
2. `run_mode`: register main image (realpath from `:2660`) before
   `load_guest_deps(path)`; keep `register_exports_current()` order.
3. `dep_phase1`: unchanged body; caller (`load_guest_deps`) registers
   the image and copies the libs delta (§5.3). If starting from HEAD,
   delete `dep_phase1`'s pre-bind capture block here.
4. `dep_phase2(img)`: signature takes the image (snap inside it);
   replace its capture block (`:2540-2552` WT / none at HEAD) with the
   §4.1 call; return −1 on bind/capture failure.
5. Rewrite `load_guest_deps` per §5 (`parent_id`, realpath dedup,
   registry-held snaps, checked phase-2 loop, no reverse-BFS). Return
   `int`; update the sole caller.
6. `capture_image_inits` per §4.2–4.3; call for main in `run_mode`
   after `:2665-2666`; delete `LoaderSnap.inits/ninits` (+ the
   `snap_save` zeroing, `:2503`) and the `run_mode` inline build
   (`:2704-2717`).
7. Topo + execution per §6; replace the flat loop body with
   `run_initializers_from(0)` + per-image loop. Keep the success-only
   destructor drains.
8. Loud caps per §8 (`g_libs[32]` in `load_file`; no other fixed caps
   remain in this path).
9. Acceptance grep gates (§9.4).

## 8. Edge cases, caps, and explicit non-goals

| Case | Required behaviour |
|---|---|
| Diamond (shared dep) | One image (realpath dedup), one capture, emitted once in topo before first dependent (§6.1) |
| Cycle A↔B, self-link | Back-edge ignored with debug line; both images run once, in-stack ancestor last of the cycle |
| Dep links main executable (upward/cyclic) | Realpath hit on image 0: edge dep→0 recorded, no second mapping, main inits once, last (§5.2) |
| Same file, different install name / symlink / spelling | One image via `realpath`; edges from every lister recorded (first edge wins per parent, §3) |
| Same install name, different resolved files | Two images (per-loader resolution); flat binds unchanged |
| Null `__mod_init_func` slot | Skipped, counted, debug-visible (§4.2) |
| Section size not a multiple of entry size | Named fatal at capture (malformed image; today the tail is silently ignored) |
| Both `__mod_init_func` and `__init_offsets` present | Both passes run, kind order (§4.2) — 02 §1.2 preserves dyld pass order |
| Slot bound to host import / `host_stub` | Passes `runnable()` via import cache; executes through import dispatch as today |
| Bind failure in dep phase 2 | No capture, load aborts 126, zero initializers run (§4.4) |
| Init target fails `runnable()` | Capture-time fatal (§4.3); §6.3 re-check is defence-in-depth |
| Init faults / returns dirty `pc` | Named fatal, whole run aborts, entry never runs (§6.3) |
| Missing dep file (`find_guest_lib` NULL) | Unchanged skip; no edge/image; debug line names install + parent. (Making absent non-weak deps fatal is a loader-policy change outside this spec.) |
| Caps | Images/records/edges: dynamic growth, `realloc` failure = named fatal. `g_libs[32]` (`:385`): 33rd dylib command in one image = named load fatal (`load_file` returns false) — a truncated lib list silently truncates the graph, which is this spec's core hazard. Queue was already dynamic; `loaded[128]`/`dep_snaps[64]` caps are deleted with those arrays, not raised |

Non-goals (documented divergences, unchanged by this spec):

- **`LC_LOAD_UPWARD_DYLIB` second pass.** tl queues upward libs like
  ordinary loads (`:383`); dyld defers them (02 §1.1). The graph
  handles them correctly for ordering/exactly-once; the deferral
  itself belongs to a load-order change.
- **`LC_LAZY_LOAD_DYLIB`.** Not collected by `load_file` today, hence
  no edge, no capture, no inits. Belongs to a lazy-loading agent;
  when it lands, its image must enter through §5.2 registration +
  §4 capture + §6.2 generic-root execution, not a new path.
- **ObjC `+load`, `__cxa_atexit` draining order, TLS init.** Untouched;
  `scan_tlv_image` call sites stay where they are.
- **System images.** `is_system_libname` (`:2558`) exclusion unchanged:
  no record, edge, capture, or execution for host counterparts.
- **Slot-overwrite semantics.** An early constructor writing a later
  image's `__mod_init_func` slot does not change the captured target
  (snapshot, invariant 4). Dyld reads at init time; the divergence
  is unobservable in practice and buys freedom from globals swapping
  at execution.

## 9. Verification

Build/run gates use the existing harness (`make test`, `Makefile:25`):
`make -C TranslationLayer test` must stay green throughout (the
existing guests are single-image or system-only, so they guard against
capture regressions on the main-image path, not ordering).

1. **Chain + diamond order fixture.** Build guest
   `main→A→C→E`, `main→B→D`, `A→D` (each image: priority constructor
   printing its name, plus a C++ namespace-scope static whose value a
   dependent reads). Expected stdout exactly `E C D A B main`, each
   name once, `D` before both `A` and `B`; `TL_DEBUG_INITS=1` order
   dump matches. (Reverse-BFS also passes this graph — fixture 2 is
   the discriminator.)
2. **Reverse-BFS discriminator.** `main→A→C`, `main→B→E`, `E→C`:
   correct DFS post-order is `C E B A main` (E after its dependency
   C); reverse-BFS emits `E C B A`. Assert `C` precedes `E`.
3. **Capture regression (the load-bearing one).** Same graph linked
   twice: `-target arm64-apple-macosx13.0` (`__init_offsets`) and
   `-target arm64-apple-macosx11.0 -Wl,-no_fixup_chains`
   (`__mod_init_func`, classic rebase/binds), plus a chained-fixups
   variant (default 11.0+ linking; confirm with
   `otool -l | grep -E 'mod_init|init_offsets|CHAINED'`). All builds:
   identical stdout/order. Pre-fix behaviour on the `__mod_init_func`
   builds: abort (exit 126) or silence from dep constructors. Verify
   with `TL_DEBUG_INITS=1` that capture lines show `mod_init=<n> > 0`
   for deps and every recorded dep target satisfies §4.3 (no target
   equals a preferred vmaddr or packed chained word).
4. **Mechanical gates.**
   - `grep -n S_MOD_INIT_FUNC_POINTERS src/tl.c` → hits only inside
     `capture_image_inits` (one site) — no second capture path.
   - `grep -n "g_dep_inits\|dep_snaps\|loaded\[\|inits\[512\]\|inits\[256\]" src/tl.c`
     → no hits.
   - `grep -n "capture_image_inits" src/tl.c` → definition + exactly
     two call sites (`dep_phase2`, `run_mode`).
5. **Bind-completeness regression (02 §5).** Dep A's initializer calls
   a function and reads a data export in dep B and in main — all
   resolve, in both 11.0 and 13.0 builds. Guards against an
   interleave-in-phase-2 refactor (invariant 3).
6. **Cycle/upward fixture.** Dep with `LC_LOAD_UPWARD_DYLIB` (or an
   ordinary load) naming the main executable's path: main inits run
   exactly once, last; debug shows the back-edge line; no second
   mapping of main (image count = deps + 1).
7. **Exactly-once / diamond-count fixture.** Diamond (fixture 1)
   with per-image constructor counters printed at exit: every count
   exactly 1, including the shared dep. Also a self-linking dep.
8. **Kind-order fixture.** One image with both `__mod_init_func` and
   `__init_offsets` sections populated (linker permitting; otherwise
   assert via capture debug counts + code inspection of pass order):
   all mod_init entries print before all offsets entries.
9. **Failure fixtures.**
   - Corrupt one dep's post-bind `__mod_init_func` slot (post-link
     patch of the file bytes is *not* sufficient for classic binds —
     rebase/bind streams rewrite it; instead use a dep whose slot
     binds to an undefined symbol resolving to `host_stub`... if no
     clean corruption vector exists, unit-verify §4.3 by temporarily
     lowering a target and observing the named capture fatal, then
     revert). Acceptable: greppable named-fatal path + fixture 3's
     garbage-class coverage.
   - Constructor that faults: exit 126, message names image/kind/seq,
     main's entry marker never prints.
10. **Scale smoke.** Synthetic ~40-dylib chain (deepest dep first in
    expected order) + wide fan-in diamond: no cap fatal, order exact,
    deepest dep's constructor observes all other statics initialized.
    Guards the deleted 64-snap/256-record/512-global cliffs.

## 10. Coordination

### 10.1 With `agents-next/22` (image registry)

22 specifies a `TlImage` query registry (path/base/slide/segments for
`_dyld_*` queries, index 0 = main, deps in `dep_phase1` order, seeded
with main's realpath for dedup — the same seeding §5.2 requires here).
The two registries must not diverge into two index spaces. Preferred
end state if both land in the same era: **one** registry whose entry
carries 22's query fields plus this spec's `inits/deps/captured/
initialized/dfs/snap` fields, with §3's `TlInitImage` as that entry's
init/graph slice. If they land separately, keep the index convention
identical (0 main, `dep_phase1` order) so the parallel arrays align
by index, and note the merge as a mechanical follow-up. Neither spec
changes the other's population points: 22 harvests at map time
(phase 1), this spec captures at bind time (phase 2) — the fields are
written at different, non-overlapping moments.

### 10.2 With the runtime `dlopen` path (22 §5.1, 02 §3.2)

When guest `dlopen` lands it reuses: §5.2 registration (realpath hit →
refcount only, no re-capture, no re-run), §4 capture (post-bind, same
function), §6.2 `run_initializers_from(new_id)` (subtree
dependencies-first), and §6.3's `initialized` flag as the
already-initialized oracle. A `dlopen` of an already-initialized image
must return without touching its records — that check is load-bearing
for OpenSSL-provider and Node-addon guests and is free if the API
shapes above are kept.

### 10.3 Deliberate divergences carried forward

Upward-lib deferral and lazy-lib loading (§8) remain divergences from
dyld. Both become one-place fixes once images carry edges and records:
upward deferral is a queue/timing change in `load_guest_deps`, lazy
loading is registration-on-first-use through the same §5.2/§4/§6.2
path. Neither requires revisiting capture or storage.
