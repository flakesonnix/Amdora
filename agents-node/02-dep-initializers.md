# 02 — Dependency initializers: dyld order for the main executable + ~40 guest dylibs

| | |
|---|---|
| Agent | 02/20 — dep initializers (`agents-node`) |
| Owns | The order in which per-image initializers (`LC_ROUTINES_64`, `__mod_init_func`, `__init_offsets`) run across the main executable and its full guest-dylib closure, and when each target is captured relative to binding |
| Status | **Partially implemented, wrong cross-image order.** tl collects dep initializers during dep loading (`dep_phase1`, `src/tl.c:2076`) into one flat array and runs them after all binds but **before** the main image's initializers (`run_mode`, `src/tl.c:2245`). The order is breadth-first load/discovery order, not dyld's dependencies-first topological order; dep `__mod_init_func` targets are captured **before** that dep's binds are applied; the 512-entry cap truncates silently |

**Decision in one paragraph:** keep tl's phase separation — map and bind the
whole closure first, run no initializer until every image's fixups are in —
but change two things: (1) capture dep `__mod_init_func` targets **after**
that dep's phase-2 binds (as the main image already does), and (2) execute
the collected initializers in a depth-first post-order over the recorded
dependency graph (dependencies first, each image once, main last), not in
BFS discovery order. Per-image records (image id, kind, runtime target)
must replace the flat `g_dep_inits[]` array so ordering, exactly-once
marking, and diagnostics survive past collection. Load order for
mapping/binding may stay BFS; only initializer *execution* order changes.

---

## 1. The dyld order to reproduce

### 1.1 Closure and cross-image order: DFS post-order, dependencies first

dyld builds the full image closure from the main executable, then
initializes bottom-up (`Loader::runInitializersBottomUpPlusUpwardLinks`):
a depth-first walk over each image's `LC_LOAD_*_DYLIB` dependencies **in
load-command order**, emitting an image's initializers only after all its
dependencies' initializers have completed (post-order). Each image is
visited and initialized **exactly once** (`beginInitializers` marks it),
which is what makes diamonds and cycles safe: a shared dependency runs
once, before its first dependent in the walk; a cycle back-edge to an
already-marked image is ignored. `LC_LOAD_UPWARD_DYLIB` images are
deferred to a second pass after the main walk. System images
(libSystem, libobjc, libc++, frameworks) sit at the bottom of this order
natively; in tl their host x86_64 counterparts already initialized when
the host process started, so tl must never interpret their initializer
sections — only guest (non-system) dylibs enter the guest walk.

Load order ≠ initialization order, and with ~40 dylibs the difference is
not cosmetic:

```text
main ──▶ A ──▶ C ──▶ E
  └─▶ B ──▶ D          (D also linked by A)
  └─────▶ D

dyld init order (DFS post-order, load-command order):  E C D A B main
tl today    (BFS discovery/collection order):          A B C D E, then main
```

A's constructors run before C's and D's in tl's order. Any A static that
reads a C or D global (a registration table, a config struct, an error
string filled by C's `_GLOBAL__sub_I`) sees zero-initialized memory
instead of the initialized value — silently wrong output, not a crash.
The deeper and more diamond-shaped the graph (the normal case at ~40
libs), the more pairs are inverted.

### 1.2 Per-image order (unchanged by graph size)

Within one image, dyld runs (`MachOAnalyzer::forEachInitializer`, after
the ObjC `+load` notification for that image):

1. the single `LC_ROUTINES_64` `init_address`, if present (the legacy
   `ld -init` entry; modern `ld` rarely emits it, dyld still honours it);
2. each `S_MOD_INIT_FUNC_POINTERS` (`__mod_init_func`) section in section
   order, entries in array order;
3. each `S_INIT_FUNC_OFFSETS` (`__init_offsets`) section in section
   order, entries in array order.

These are separate passes by kind, not interleaved by section address.
In practice an image carries at most one of (2)/(3), so interleaving is
harmless today — but preserve the pass order; it costs nothing.

### 1.3 The three target forms and when each may be read

| Form | Encoding | Runtime target | Safe to capture |
|---|---|---|---|
| `LC_ROUTINES_64` | one preferred vmaddr in the load command | `init_address + slide` | after `map_guest` slides it (tl does: `src/tl.c:481`) |
| `__init_offsets` (`S_INIT_FUNC_OFFSETS`, `__TEXT`, read-only) | `uint32` offsets from the image's preferred base | `image_actual_base + offset` | any time after mapping; slide-invariant, no fixup entry exists to wait for |
| `__mod_init_func` (`S_MOD_INIT_FUNC_POINTERS`) | array of 8-byte pointers | slot contents **after fixups** | **only after that image's binds/rebases are applied** — pre-fixup slots hold preferred vmaddrs (classic) or packed chained-fixup bits (chained), neither of which is a runnable address |

Per-image bases matter for `__init_offsets`: each dep `i` contributes
`g_image_actual_i + offset`, resolved against its *own* reservation and
slide at collection time. A flat array of already-absolute runtime
addresses (what tl builds) is numerically fine, but only because the
capture-time base is baked in and images are never remapped.

---

## 2. What tl currently does (verified in `src/tl.c`)

### 2.1 Load sequence in `run_mode` (`:2200`)

```text
load_file(main) → map_guest(main) → register_exports(main)
→ load_guest_deps(main_path)
    BFS over non-system libs (queue, :2169-2192):
      per dep: dep_phase1 (:2076)  — swap globals, load_file + map_guest,
                 register_exports, COLLECT inits → flat g_dep_inits[], save LoaderSnap
      after queue drains: dep_phase2 (:2102) per snap, in BFS order —
                 apply_image_binds(dep)
→ apply_image_binds(main)                                  (:2208)
→ build guest stack (argc/argv/envp/apple)
→ build inits[] = g_dep_inits[0..n) ++ main LC_ROUTINES ++ main sections   (:2245)
→ for each init: save cpu, pc=target, x30=0, run_interp(), restore cpu   (:2261)
→ run_interp at LC_MAIN entry
```

System libraries are excluded from the guest queue by name matching
(`is_system_libname`, `:2111`: `/usr/lib/libSystem`, `libobjc`,
`/System/Library/Frameworks/`, `libc++`, `libgcc`). Their initializers
are never interpreted — correct, the host copies already ran natively.
Guest dep dedup is by install-name string, then by resolved candidate
path (`loaded[]`, `:2172-2181`), so a dylib reached twice in the BFS is
mapped and collected once.

### 2.2 Collection details and their defects

`dep_phase1` (`:2084-2094`) appends, per dep, in this order: `LC_ROUTINES`
target, then every `S_INIT_FUNC_OFFSETS`/`S_MOD_INIT_FUNC_POINTERS` section
in `g_sections` order (interleaved by section, not by dyld's kind passes —
benign in practice, §1.2). Against §1.3:

- **`LC_ROUTINES_64`: correct.** `map_guest` has already added the slide
  (`g_routines_init_pref += g_slide`, `:481`) before collection.
- **`__init_offsets`: correct.** `g_image_actual + arr[i]` with this dep's
  own base; offsets are fixup-free.
- **`__mod_init_func`: captured too early — the load-bearing bug.**
  `dep_phase1` reads the slots *before* `dep_phase2` applies that dep's
  binds. The stored "target" is the raw file value: a preferred vmaddr
  needing `+slide` (classic rebase stream not yet applied) or packed
  chained-fixup bits (garbage as a pointer). The main image does this
  correctly — its sections are read in `run_mode` after
  `apply_image_binds(main)` — so the same loader has two different
  capture times for the same section type. Modern images
  (macOS 12+) carry `__init_offsets` instead, which is why this is
  latent rather than loud on recent guests; an older dep with a real
  `__mod_init_func` array jumps into unmapped/preferred space and aborts
  the run (exit 126) before main ever executes.

### 2.3 Execution details

- **Order:** flat BFS collection order, then main's — i.e. load order,
  not topological (§1.1). No per-image grouping survives: `g_dep_inits[]`
  (`:223`) holds bare addresses with no image id, kind, or index, so
  post-hoc reordering is impossible without re-reading sections, and a
  fatal init reports only an address (`:2265`), not which of ~40 images
  or which entry it was. `TL_DEBUG_INITS` dumps the combined list once,
  with the *main* image's slide/base only.
- **Timing relative to binds:** execution happens after every dep's
  phase-2 binds **and** after main's binds. No initializer runs against
  half-bound images at execution time — this part mirrors dyld's
  fixup-everything-then-initialize phasing and should be kept.
- **Arguments/state:** each init runs with the saved main-entry CPU
  (`x0=argc, x1=argv, x2=envp, x3=apple`, `sp0`), `x30=0` return
  sentinel, registers restored after each success — the dyld
  `Initializer(argc, argv, envp, apple, …)` shape with `x4=0`. Guest
  memory writes persist; register damage does not.
- **Caps truncate silently:** `g_dep_inits` and the run list are both
  512 entries with `if (n < 512)` guards and no diagnostic — overflow
  drops later deps' inits and can starve the main image's own entries
  entirely. Per-image `g_libs[32]` (`:107`, `:287`) silently drops a
  dep's 33rd+ load commands, and `dep_snaps[64]` (`:2185`) *frees* (never
  binds) snapshots past 64 while their already-collected inits still run
  unbound. All under the ~40-lib nominal case, all worth failing loudly.
- **Exactly once:** by construction in a single `run_mode` pass (deduped
  BFS + one execution loop), but there is no per-image initialized flag
  and `g_dep_inits` is never cleared or marked consumed. The main
  executable itself is not in the dedup set: a dep that links back to the
  main executable's path (`LC_LOAD_UPWARD_DYLIB` cycles, or the same
  file reached under a different install name that resolves to a
  different `realpath` spelling) would be mapped a second time as a
  "dep", its initializers collected and run, and then run *again* as the
  main image's own inits — at two different addresses.

---

## 3. Risks

### 3.1 Running dep inits before binds complete

At **execution** time tl is safe (§2.3): all exports are registered
during the BFS phase 1, all dep phase-2 binds and main binds are applied
before the first initializer runs, so a dep constructor that calls into
a sibling dep, reads a sibling's exported data variable, or calls a
main-exported function all see final bound pointers. Two hazards remain:

1. **Capture-time (live bug, §2.2):** dep `__mod_init_func` targets are
   snapshots of pre-bind slots. Executing them is equivalent to running
   before binds complete, one level removed — the *address* is stale
   even though the *call* happens after binding.
2. **Refactor hazard:** the tempting "fix" for order — run each dep's
   inits immediately after its own phase 2 — would break the phase
   separation. A dep init running before a later dep's phase 2 sees that
   dep's GOT/data slots still holding preferred or chained-bit values;
   running any dep init before `apply_image_binds(main)` leaves
   dep→main imports (functions and data) unresolved the same way.
   dyld's contract is bind-everything-first, then initialize
   bottom-up; bound ≠ initialized, and only the second is ordered.
   Keep all binds before all inits; reorder only the inits.

Note the residual semantic gap even after both fixes: a dep init in
correct topo order can still *call* a later dep's function (not its
initializer) — dyld allows this too, pointers are bound, callee statics
are simply not yet constructed. Topological order minimizes, not
eliminates, read-before-init across unrelated images.

### 3.2 Running twice (or zero times)

C/C++ namespace-scope initializers are **not idempotent**: re-running a
`__GLOBAL__sub_I_*` wrapper re-executes every dynamic initialization,
re-registers every destructor via `__cxa_atexit` (→ double destruction /
double free at exit drain), and re-appends to any registry the
constructor populates. Function-local statics survive via their
`__cxa_guard`, which is precisely why double-run bugs present as
"works for the singleton, corrupts the registry." Twice-run also
re-runs `constructor`/`constructor(N)` functions and would double-run
ObjC `+load` scheduling if that layer lands on the same list.

tl's current guards (single pass, install+realpath dedup) cover the
common diamond. The gaps, in order of likelihood at ~40 libs:

- **Main-as-dep / upward cycles** (§2.3): no identity check against the
  main image's realpath, and no initialized flag — the one path that
  plausibly double-runs today.
- **Future `dlopen` emulation:** a guest `dlopen` of an already-loaded
  dep that re-enters collection would re-collect and re-run its inits;
  there is no "already initialized" state to consult.
- **Zero times:** silent 512-cap truncation, 32-lib-command cap, or a
  dep whose `find_guest_lib` fails (`continue`, `:2178`) — its inits
  never run and its exports never register, surfacing only as a
  host-stub/zero bind at first use. `LC_LAZY_LOAD_DYLIB` deps are not
  queued at all (`load_file` collects only LOAD/WEAK/REEXPORT/UPWARD,
  `:285`); dyld defers those images, and their inits, until first use —
  tl currently gets neither.

### 3.3 Wrong order presented as a binding problem

BFS order (§1.1) and capture-before-bind (§2.2) produce overlapping
symptoms — a dep constructor reading a sibling's zeroed global — with
different fixes. Diagnose distinctly: if the value is zero but the
pointer was correct, it is order; if the constructor itself faults at
entry, it is capture. The flat list (§2.3) currently prevents telling
them apart from logs alone.

---

## 4. Required changes (minimal shape)

1. **Per-image init records.** Replace/augment `g_dep_inits[]` with
   `{image_id, kind, runtime_target}` captured per dep, retaining the
   dep graph edges (loader image → each queued dep, from
   `dep_snaps`/libs lists already saved in `LoaderSnap`).
2. **Capture `__mod_init_func` after binds.** Move all three forms'
   capture to a post-phase-2 pass per image (uniform, simplest):
   `LC_ROUTINES`/`__init_offsets` are slide-safe anywhere, and reading
   them post-bind costs nothing. The main image already reads post-bind;
   align deps with it.
3. **Topological execution.** After the BFS load completes, DFS
   post-order from the main image over the recorded edges (visited set
   keyed by resolved realpath, seeded with the main executable so
   upward/cyclic back-edges are exactly-once), system images excluded
   as today. Execute each image's records in §1.2 kind-pass order.
   Mapping/binding order is unchanged — only init execution is sorted.
4. **Exactly-once state.** Per-image `initialized` flag set before
   running its list; skip already-initialized images wherever a future
   `dlopen` path might re-enter. Seed the visited set with main's
   realpath during dep dedup.
5. **Loud caps.** Overflow of the init list (or 32-lib/64-snap limits)
   is a load error naming the image and count, never silent truncation.
6. **Diagnostics.** Fatal-init message gains image path/name, kind, and
   index (`tl.c:2265` site); `TL_DEBUG_INITS` prints per-image lists in
   execution order after sorting.

## 5. Verification sketch

- **Chain + diamond fixture:** `main→A→C→E`, `main→B→D`, `A→D`, each
  image printing `(ctx)`/name from a priority constructor and a C++
  static; expected stdout is the §1.1 post-order (`E C D A B main`),
  each name exactly once, `D` before both dependents.
- **Capture regression:** same graph linked for `macosx11.0`
  (`__mod_init_func`, classic/chained) — dep constructor output must
  appear (today: abort or silence), identical order to the
  `macosx13.0` (`__init_offsets`) build.
- **No-bind-completeness regression:** dep A init calls a function and
  reads a data export in dep B and in main; all resolve (passes today on
  binding, guards against an interleave-in-phase-2 refactor).
- **Cycle/upward fixture:** dep linking back to the main executable
  path; main inits run exactly once.
- **Scale smoke:** synthetic ~40-dylib chain (deepest dep first in
  expected order) confirms no cap truncation and reversed-BFS would
  visibly fail the order assertion.
