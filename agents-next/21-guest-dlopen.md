# 21 — Guest `dlopen` / `dlsym` / `dlclose` intercepts

| | |
|---|---|
| Agent | 21/50 — guest dlopen |
| Owns | `dlopen`, `dlsym` (rewrite), `dlclose`, `dlerror`, `dladdr` intercepts in `host_call_dispatch`; a persistent guest-image registry; loading guest dylibs at run time via the existing dep machinery (`dep_phase1` / `dep_phase2` / `LoaderSnap`); synthetic handle representation; per-image export lookup with host fallback |
| Inputs | `src/tl.c` current dep machinery (`dep_phase1`, `dep_phase2`, `LoaderSnap`, `find_guest_lib`, `load_guest_deps`, `resolve_symbol`, `guest_sym_add`/`guest_sym_lookup`, `trie_walk`/`register_exports_current`, `run_guest_fn2`, `drain_atexit_filtered`, existing `dlsym` intercept); `agents-node/05-openssl-init.md` §4 (provider modules — the load-bearing consumer); `agents-node/02-dep-initializers.md` (init capture timing) |
| Output | This spec: decision tree, handle encoding, registry struct, load sequence, lock discipline, change list (§9), acceptance tests (§10). No code in this doc. |

**Headline decisions**

1. **Guest-load anything arm64 that is not a system library; host-load everything
   else.** `dlopen` first checks a persistent image registry (already-loaded?
   return the same handle, refcount++). Otherwise it resolves candidates with
   `find_guest_lib`'s priority order, probes each candidate's arch *before*
   touching loader globals, and guest-loads the first arm64 candidate via
   `dep_phase1` + `dep_phase2`, running its initializers synchronously before
   returning. System paths (`is_system_libname`) skip the probe entirely and go
   straight to host `dlopen` — a fat `/usr/lib` dylib *has* an arm64 slice and
   must never be guest-loaded (same exclusion as `load_guest_deps`).
2. **Handle = `image_actual | 1`, validated by exact registry match.**
   `image_actual` is page-aligned, so bit 0 is free; exact-match validation
   against the registry (not bit tests) is what distinguishes guest handles
   from host handles, `RTLD_DEFAULT` (0) and `RTLD_NEXT` ((void*)-1).
3. **`dlsym` becomes handle-aware and stops masking misses.** Today it ignores
   its handle argument, resolves by name globally, and returns `host_stub` on a
   miss (guest sees a non-NULL "found" pointer). New behaviour: guest handle →
   that image's exports only, miss → NULL + `dlerror`; `RTLD_DEFAULT` → guest
   global, then host, miss → NULL + `dlerror`; host handle → host `dlsym`.
4. **`dlclose` finalizes and leaks.** Refcount--; at zero, drain the image's
   `__cxa_atexit` nodes (DSO-range match) and keep the mapping, exports and
   `LoaderSnap` forever. Re-`dlopen` of a closed handle revives it without
   re-running initializers. There is no guest-unload path in TL and dangling
   guest pointers make unmapping unsafe.
5. **Per-image export tables are a required refactor, not an optimisation.**
   `guest_sym_add` is now first-wins via hash, so a second image exporting
   `_OSSL_provider_init` contributes *nothing* to the global table — a
   "[before, after) slice of `g_guest_syms`" capture cannot recover its exports.
   `trie_walk`/`register_exports_current` gain a per-image sink (see §2.2).

---

## 1. Current state (verified in `src/tl.c`)

Function names below are stable; line numbers drift as sibling agents land —
grep the name.

| Piece | State today | Consequence for this spec |
|---|---|---|
| `dlopen`, `dlclose`, `dlerror`, `dladdr` | **No intercepts.** Guest calls fall through `host_call_dispatch` to the generic host-call path. | Guest `dlopen("/opt/homebrew/…/legacy.dylib")` reaches host dyld with an arm64 path → fails (05 §4.2). This spec adds all four next to the `dlsym` block. |
| `dlsym` intercept | Copies the name (≤255 bytes, silent truncation), **ignores handle in `x0`**, calls `resolve_symbol(buf)`. | Wrong provider wins as soon as two modules export the same name (05 §4.3 step 4). Miss returns `host_stub` address, not NULL. Both fixed in §4. |
| `resolve_symbol` | Cache-first (`g_imports`, name-only), then guest global (`guest_sym_lookup`, both `_` spellings), then host `dlsym` over libSystem / `RTLD_DEFAULT` / `g_libhandles`, else `host_stub`. | Binds during a runtime `dlopen` inherit all of this — including the cache-first trap (§3.4). Flat-namespace, first-definition-wins, is TL's model everywhere; this spec keeps it for *binds* and overrides it only for `dlsym(handle, …)`. |
| `guest_sym_add` / `guest_sym_lookup` | Hash table, **first-wins dedup** (second registration of a name is dropped). | Per-image tables required (§2.2); global registration still happens for bind resolution, first-wins preserved. |
| `dep_phase1(path) → LoaderSnap*` | `snap_save` caller globals → `load_file` + `map_guest` → `register_exports_current` → `snap_save` into heap `ds` → `snap_restore` caller. Increments `g_dep_images_count`. | Reused as-is for the map+exports step, with one signature change (per-image sink, §9). Note `snap_*` does **not** roll back `g_guest_syms`, regions, `g_imports`, or `g_dep_images_count` — exports/mappings persisting is exactly what a dlopen'd image needs. |
| `dep_phase2(ds) → int` | Restores `ds` globals, `apply_image_binds()`, then captures `ds->inits[256]` post-bind (`LC_ROUTINES_64`, `S_INIT_FUNC_OFFSETS`, `S_MOD_INIT_FUNC_POINTERS` — the capture-after-bind fix from 02 is in). | Reused as-is. The dlopen path runs `ds->inits` itself and must **not** append to `g_dep_inits` (startup-only list, already consumed by `run_mode`). |
| `load_guest_deps` | BFS over non-system `LC_LOAD_*` libs, dedup by install string + realpath; `dep_phase2` per snap; copies inits into `g_dep_inits` in reverse load order; **frees every `LoaderSnap`**; registry: none. | Must be changed to seed the new registry and retain snaps (§2.3), otherwise `dlopen` of an already-`LC_LOAD`ed dylib would map a second copy and re-run its constructors. |
| `find_guest_lib(install, loader_dir, exec_dir, root)` | Candidate priority: absolute as-is → `@@HOMEBREW_CELLAR/PREFIX@@` → `@rpath` expansion over current `g_rpaths` → `@loader_path` / `@executable_path` → relative-to-loader → recursive basename search under `root` (depth 6). Returns first *existing* file, arch-blind. | Priority order reused; arch filtering added by probing candidates (§3.2). The `g_rpaths` it reads are whichever image's globals are current — at run time that is main's unless the caller's snap is swapped in (§3.2). |
| `load_file` | Fat: first `CPU_TYPE_ARM64` slice (arm64e included — subtype unchecked). Prints to stderr and returns false on missing/no-arm64/non-Mach-O/no-entry. `g_file` malloc'd, never freed. | Arch probe (§3.2) runs *before* `dep_phase1` so host-only files never hit the noisy path. `g_file` leak per image is accepted and pinned by the retained snap. A dylib with no `__text` fails the `g_entry_pref` fallback — providers have `__text`; documented limitation (§11). |
| `run_guest_fn2(fn, a0, a1)` + `_Thread_local` handler stack | Saves/restores the whole `Cpu`, runs `fn` with `x30=0` sentinel on a scratch stack. | Initializer execution mechanism (§3.5). Zeroes registers except `x0/x1` — `__init_offsets` targets take no arguments in practice (cf. 05 §2.1); `run_mode`'s startup loop keeps argc/argv in `x0..x3`, a benign difference. |
| `atexit_push` / `drain_atexit_filtered(dso)` | Linked list under `g_atexit_lock`; filter `0` = drain all, else exact `dso` match. `__cxa_finalize` intercept drains by its `x0`. | `dlclose` needs a *range* variant (§5) because guest DSO handles are `&__dso_handle` inside the image, and libcrypto registers with `dso=0` (05 §2.1) — exact match on `image_actual` would miss both. |
| `dyld_image_count` / `dyld_get_image_{name,header,vmaddr_slide}` | Count = `1 + g_dep_images_count`; name/header/slide answer **index 0 only** (main), `0` otherwise. | `g_dep_images_count++` in `dep_phase1` already counts dlopen'd images. Index>0 answers come from the registry (§6) once it is seeded in load order. |
| `map_guest` / regions | Fresh `mmap` reservation per image (kernel-chosen base, page-aligned), segments `MAP_FIXED` at `vmaddr+slide`, `add_region` per segment. Reused verbatim — no changes needed. | `image_actual` is therefore always page-aligned (handle bit 0 free) and each image occupies a disjoint, registered VA range (dladdr / caller-image derivation, §6). |

---

## 2. Image registry and handles

### 2.1 `GuestImage` — one record per mapped guest image

```c
typedef struct GuestImage {
    char *path;                 // canonical realpath (main: g_guest_exec_path)
    uint64_t actual;            // image_actual — handle is actual|1
    uint64_t slide;             // ds->slide (main: g_slide)
    uint64_t lo, hi;            // [actual, actual+span) — span as in map_guest
    GuestSym *syms;             // per-image exports, BOTH spellings (see §2.2)
    int nsyms, symcap;
    LoaderSnap *snap;           // retained for image lifetime; snap->inits valid
                                // after dep_phase2 (NULL for main)
    int refcount;               // dlopen/dlclose; LC_LOAD/main images start at 1
    int mode;                   // RTLD_GLOBAL/LOCAL as passed (informational, §3.6)
    int state;                  // LOADING, LOADED, CLOSED, FAILED
    int is_main;
    struct GuestImage *next;    // single list in LOAD order (dyld index order)
} GuestImage;
static GuestImage *g_images;    // head = most recently loaded; also keep
                                // a tail/append or index array for dyld_* (§6)
```

Invariants: one record per mapping, keyed by `path` (realpath); `actual`
unique (mmap reservations are disjoint); records are never freed (closed
images stay, §5). Registry contains, in load order: main, every `LC_LOAD`
dep, every guest-dlopen'd image, and (created at phase1) the in-progress
closure of a running `dlopen` in state `LOADING`.

### 2.2 Per-image exports: `trie_walk` sink refactor

`register_exports_current` currently walks the trie into the global table
only. Change to:

```c
static void trie_walk(..., GuestImage *img);          // NULL = legacy behaviour
static void register_exports_current(GuestImage *img); // NULL tolerated
static LoaderSnap* dep_phase1(const char *path, GuestImage *img);
```

When `img != NULL`, each terminal appends `(strdup(name), image_actual+addr)`
to `img->syms` **and** calls `guest_sym_add` (global first-wins, unchanged);
the underscore-variant pass appends to both tables the same way it does
today. Lookup tries the spellings as-is, `"_"+name`, and `name+1` if it
starts with `_` (exports tries already carry both variants, so the first
form usually hits).

Why not slice `[before, after)` of `g_guest_syms`? `guest_sym_add` drops
duplicates, so image 2's `_OSSL_provider_init` never enters the range.
(Slicing was viable before the hash dedup; it is not now.) All callers
migrate to passing an image: main in `run_mode`, deps in
`dep_phase1` via `load_guest_deps`, dlopen in §3.5.

### 2.3 Seeding at startup (required change to `load_guest_deps`)

- `run_mode`: after `register_exports_current(main_img)`, create the main
  record (`actual = g_guest_image_actual`, `slide = g_slide`, `is_main=1`,
  `refcount=1`, `state=LOADED`, `snap=NULL`).
- `load_guest_deps`: per dep, allocate the record *before* `dep_phase1`
  (so it exists in `LOADING` state), pass it in, fill `actual/slide/lo/hi`
  from globals after phase1 (or inside `dep_phase1` — preferred, one place),
  and **retain `ds` in the record instead of `free(dep_snaps[i])`**.
  `refcount=1`, `mode=RTLD_GLOBAL|RTLD_LOCAL` (n/a), `state=LOADED` after
  its `dep_phase2`.
- Dedup in the BFS already prevents double-mapping; the registry is the
  runtime-visible form of the same invariant.

Fallback if seeding is deferred: `dlopen` of an `LC_LOAD`ed path maps a
second copy at a new base, re-runs constructors, and `dlsym(handle)` returns
addresses in the copy while binds still resolve to the original — silently
incoherent. Seeding is therefore **not optional** for correctness; it is
listed first in §9.

### 2.4 Handle encoding and classification

```c
#define TL_HANDLE_TAG 1
handle(img)            = img->actual | TL_HANDLE_TAG
guest_image_of(h)      = exact registry match on (h & ~1ULL) == img->actual
```

Classification in every intercept (§4/§5), in order:

1. `h == 0` → `RTLD_DEFAULT`.
2. `h == (void*)(uintptr_t)-1` → `RTLD_NEXT`.
3. Exact registry hit (under `g_dl_lock`) → guest image (any state).
4. Otherwise → host handle (created by our host fallback, or by guest code
   that obtained one from a host library it called directly).

Rationale vs. alternatives: the tag bit + exact match cannot collide with
`RTLD_DEFAULT`/`RTLD_NEXT`, page-aligned host `dlopen` handles, or any guest
VA (guest code only ever sees values we minted). A synthetic magic constant
(`0x544C…|index`) was rejected: `actual|1` keeps `dlsym` results, `dladdr`
`dli_fbase`, and `dyld_get_image_header` mutually consistent, and lets
caller-image derivation (§6) work by range containment alone. Handle values
are opaque per POSIX; guest code must not dereference them (it cannot — the
bit-0-set value is not a valid pointer, which is fine).

`dlopen(NULL, …)` returns the main image's handle. `dlsym` on it behaves as
`RTLD_DEFAULT` for guest symbols (main + closure are the searched set —
POSIX leaves this loosely defined; documented divergence, §4).

---

## 3. `dlopen(path, mode)` intercept

Placement: in `host_call_dispatch`, adjacent to (before) the existing
`dlsym` block; pattern-identical to neighbours — read `cpu.x[0]` (path),
`cpu.x[1]` (mode), set `cpu.x[0]`, `cpu.pc = strip_pac(cpu.x[30])`, return.
Path copy: bounded guest-C-string reader into a 4096-byte buffer (same
`rd_mem` loop as the `dlsym` block, larger cap; overlong → NULL + dlerror).
Whole body runs under `g_dl_lock` (§8).

### 3.1 Decision tree

```
path == NULL            -> main-image handle (§2.4); refcount++ on main record
registry hit (realpath) -> refcount++; return handle          (no re-init, §5 revive)
mode & RTLD_NOLOAD      -> NULL + dlerror("image not found")  (dyld would return
                            the handle only if already loaded — handled above)
is_system_libname(path) -> HOST fallback (§3.7) with the path as given
resolve candidates      -> §3.2; none exist -> NULL + dlerror
first arm64 candidate   -> GUEST load (§3.3–§3.5)
only host-arch candidates -> HOST fallback with that path + trace warning (§3.7)
not a Mach-O            -> NULL + dlerror
```

`realpath` canonicalization: resolve first, `realpath()` the winner (as
`load_guest_deps` does), then registry-check by canonical path — this also
closes the "same file, different spelling" hole §3.1's first-hit check alone
would miss. Hardlinks (same inode, different realpath) still double-load;
acceptable v1, noted in §11.

### 3.2 Resolution and arch probe

Candidate enumeration reuses `find_guest_lib`'s priority order. Minimal
implementation: add a `want_arm64` out-param variant or a candidate-list
helper extracted from `find_guest_lib`; the `LC_LOAD` call site keeps today's
behaviour in v1. Two runtime-specific adjustments:

- **Loader-relative paths.** `loader_dir` = directory of the *calling* image
  (`dirname(img->path)`), caller derived from the return address
  `cpu.x[30]` by range containment (§6); fallback: main's directory
  (`dirname(g_guest_exec_path)`). `exec_dir` and `root` follow
  `load_guest_deps` (`root = exec_dir/../../..`).
- **`@rpath` expansion** reads `g_rpaths`. At run time those globals hold
  main's rpaths. If the caller is a dlopen'd/dep image, swap its snap's
  rpaths in (registry retains snaps — this is free) around candidate
  generation, restore after. `dep_phase2` already does exactly this
  save/restore dance for binds.
- **Bare names** (no `/`, no `@`-prefix): also try `loader_dir/name` and
  `exec_dir/name` before the recursive basename search (dyld searches
  rpaths + system paths; TL has no `DYLD_LIBRARY_PATH` — documented).

Arch probe (new helper, runs on the host file before any loader global is
touched):

```c
enum probe { PROBE_GUEST, PROBE_HOST, PROBE_NOT_MACHO, PROBE_MISSING };
static int probe_mach(const char *path);
// fopen; read magic.
//  FAT_MAGIC/CIGAM: any arch cputype==CPU_TYPE_ARM64 (BE fields) -> GUEST,
//                   else HOST.   thin MH_MAGIC_64: cputype&0xFFFFFF==12 -> GUEST,
//                   else HOST.   anything else -> NOT_MACHO.  fopen fail -> MISSING.
```

Mirroring `load_file`'s slice choice exactly (arm64e passes via cputype)
keeps probe and loader in agreement. Directory candidates (framework
bundles): try `<path>/<basename>` then `<path>/Versions/Current/<basename>`
before probing — stretch item, most dlopen users pass the binary path.

### 3.3 Guest load: map + exports

```
img = new GuestImage{path=realpath, state=LOADING, refcount=1, mode}
insert into registry                     // recursive dlopen(same) finds it (§8)
ds = dep_phase1(img->path, img)          // load_file+map_guest+exports(both tables)
if (!ds) { img->state=FAILED; dlerror; return NULL; }   // §3.8 failure notes
img->snap = ds;  (actual/slide/lo/hi filled by dep_phase1)
```

### 3.4 Recursive closure, then binds

The new image's own `LC_LOAD_*` deps (in `ds->libs`, non-system) must be
guest-loaded first — same walk as `load_guest_deps`, scoped to this subtree:

1. BFS from `ds->libs[before_libs..]` (the `before_libs` idiom in
   `load_guest_deps`: `load_file` appends this image's libs to `g_libs` and
   snapshot-restore truncates them; read `ds->libs` instead), resolving via
   §3.2, skipping registry hits and system libs. Each new dep gets a
   registry record + `dep_phase1` as in §3.3. `LOADING` records make cycles
   benign (back-edge = registry hit).
2. `dep_phase2` for the collected snaps **in BFS order** (binds are
   order-insensitive under first-wins globals), including the new image
   itself last. Binds resolve through `resolve_symbol` unchanged: guest
   global (now including the new image's and its closure's exports — the
   normal case: a provider binding to guest libcrypto), else host.

**Cache-first caveat (document, do not fix here):** `resolve_symbol` checks
the name-only `g_imports` cache before guest lookup. A symbol previously
bound to a host address (because the dlopen'd image wasn't loaded yet) will
bind the new image to that host address too, and vice versa. This is TL's
existing flat-namespace behaviour for the whole `LC_LOAD` closure; runtime
dlopen inherits it. Per-image bind scoping is out of scope (§11). Note the
mitigation that already exists: dep phase2 binds at load time, before the
image's initializers run, so symbols the image needs from *itself* or its
closure are registered by then.

### 3.5 Initializers — synchronous, deps-first

After all phase2 binds in the closure complete: for each image in **reverse
BFS collection order** (deps before dependents — the same approximation
`load_guest_deps` uses when copying into `g_dep_inits`), run its captured
`ds->inits` via `run_guest_fn2(fn, 0, 0)`, skipping non-region targets.
Only then set `state=LOADED` and return the handle. This matches dyld's
contract (constructors complete before `dlopen` returns) and 05 §4.3 step 2.
Captured targets are post-bind (02 fix), so `S_MOD_INIT_FUNC_POINTERS`
slots are final pointers, `S_INIT_FUNC_OFFSETS` are base-relative — both
safe by the time `dep_phase2` returns.

Failure honesty: `run_guest_fn2` cannot report an interpreter fault (the
run dies via the fault handler, as at startup). A constructor that faults
kills the process exactly like a startup initializer does; there is no
"return NULL from dlopen" path for it in v1 (§11).

### 3.6 Mode bits

| Bit (Darwin `<dlfcn.h>`) | Guest path | Host path |
|---|---|---|
| `RTLD_LAZY` / `RTLD_NOW` | ignored — TL binds eagerly in `dep_phase2` | passed through; if neither set, OR in `RTLD_NOW` |
| `RTLD_LOCAL` / `RTLD_GLOBAL` | recorded in `img->mode`; **not enforced** — exports enter the global table at phase1 because phase2 binds need them there. `dlsym(RTLD_DEFAULT)` can therefore find LOCAL symbols. Documented flat-namespace divergence, same as the `LC_LOAD` model. | passed through |
| `RTLD_NOLOAD` | honoured (§3.1) | passed through (host handles it) |
| `RTLD_NODELETE`, `RTLD_FIRST`, others | ignored (we never unload anyway) | mask out `RTLD_FIRST` before passthrough |

### 3.7 Host fallback

For system paths and x86_64-only candidates: call host
`dlopen(resolved_path, hostflags)` directly (we are host code in the
intercept — no `tl_host_call` needed). On success return the host handle
verbatim; on failure copy host `dlerror()` immediately into the TL error
buffer (§6) and return NULL. Log under `g_trace_imports`:
`tl-run: dlopen <path> -> host <handle>` / `-> guest <actual>`.

**Mixing warning (05 §1.3/§4.2):** if the only candidate is x86_64 and the
path matches `*/ossl-modules/*.dylib` (or more generally, the file was a
basename-recursion fallback under a brew root), host-loading it into a
guest libcrypto process crashes on callback. This is the guest's explicit
action — TL still does it (dyld semantics) but traces a warning naming the
path and the Model-A/Model-B hazard from 05. In the common OpenSSL case
the arm64 bottle file *is* findable (§7), so this is the exception path.

### 3.8 Failure surface

`dlopen` returning NULL must be quiet process-wise: no `exit(126)`, no
stderr spam beyond trace. Failure rows: candidate missing/not-Mach-O →
`dlopen(<path>, <mode>): image not found`; `dep_phase1` NULL → same shape
with underlying reason appended when known; `dep_phase2` bind failure →
`dlopen(<path>, <mode>): image binding failed` (image stays in registry as
`FAILED`, mapping leaked, exports partially registered — a retry returns
NULL from the `FAILED` hit instead of double-mapping; §11). All set the
TL `dlerror` buffer (§6). This is what makes 05's provider failure surface
as a queued OpenSSL error instead of a TL fatal.

---

## 4. `dlsym(handle, name)` intercept (rewrite)

Replaces the current block wholesale. Name copy: bounded reader, cap 1024
(symbols longer than that are pathological; truncate → NULL + dlerror rather
than today's silent 255 cut). Spelling candidates per lookup, in order:
`name`, `"_"+name` (if no leading `_`), `name+1` (if leading `_`).

| Handle | Search | Miss |
|---|---|---|
| Guest image (registry hit) | **That image's `img->syms` only** — first candidate spelling that hits wins. No global, no host. This is the fix 05 §4.3 step 4 requires: two providers both exporting `_OSSL_provider_init` resolve per-handle. | NULL + `dlerror("<path>: symbol not found: <name>")` shape |
| `RTLD_DEFAULT` (0) | (1) guest global — open-code the `guest_sym_lookup` both-spellings probe *without* the `resolve_symbol` cache and *without* `host_stub` fallback; (2) host `dlsym(RTLD_DEFAULT, candidate)` for each spelling (host dyld wants the Mach-O `_` spelling — try candidate forms). | NULL + dlerror (copied from host `dlerror()` if the host leg ran) |
| `RTLD_NEXT` (-1) | Best effort: caller image = image containing `cpu.x[30]` (§6); search images after it in load order (per-image tables), then the `RTLD_DEFAULT` chain. No caller identified → `RTLD_DEFAULT` behaviour + one trace note. (POSIX-exact NEXT needs caller tracking TL doesn't have; OpenSSL does not use it.) | NULL + dlerror |
| Host handle | Host `dlsym(handle, name)` via the resolved host `fn` pointer the intercept already receives; spelling candidates each tried natively. | NULL; copy host `dlerror()` into TL buffer before returning |
| Main-image handle | Falls under guest-image hit; special-case: treat as `RTLD_DEFAULT` guest leg (§2.4). | as `RTLD_DEFAULT` |

Rules that apply to all rows:

- **Never return `host_stub`.** A miss is NULL — guests test for NULL (05
  §4.2's provider-load shape depends on it).
- Data symbols return their VA (`img->syms` addr) — identity mapping makes
  guest dereference direct; function symbols return guest VA for the
  interpreter or host VA for host handles, matching the image that defined
  them. No conversion layer.
- `resolve_symbol` is **not** called from the guest-handle leg (cache-first
  would defeat per-image semantics). The `RTLD_DEFAULT` leg deliberately
  bypasses its cache too — it must observe images loaded after any earlier
  resolution of the same name… except that a *bind* already cached an
  address in `g_imports`. `dlsym` bypassing the cache finds the current
  first-wins guest definition; binds keep their snapshot. Documented;
  acceptable for v1 (dyld's cache invalidation is exactly-once binding, and
  TL binds eagerly).
- Weak/stub trie entries (`flags & 0x10`) resolve to whatever `trie_walk`
  stored at registration — `dlsym` inherits existing behaviour, no new
  handling.

---

## 5. `dlclose(handle)` intercept

| Handle | Behaviour |
|---|---|
| Guest, refcount > 1 | refcount--, return 0. |
| Guest, refcount → 0 | Run finalizers, set `state=CLOSED`, retain everything, return 0 (§5.1). |
| Guest, already closed / `FAILED` | return 0 without touching refcount (idempotent-ish; dyld leaves double-close undefined — TL chooses not to crash). Trace note. |
| `RTLD_DEFAULT` / `RTLD_NEXT` / unknown | return 1 (nonzero per POSIX failure convention) + dlerror `dlclose: invalid handle`. No state change. |
| Host | `((int(*)(void*))fn)(handle)` passthrough, return its code. Covers handles our own host fallback minted. |

### 5.1 Finalization = filtered atexit drain, then leak

New helper next to `drain_atexit_filtered`:

```c
static void drain_atexit_range(GuestImage *img);  // nodes with
    // dso==img->actual OR img->lo <= dso < img->hi, LIFO, via run_guest_handler
```

Range (not exact) matching is required: guest `__dso_handle` addresses lie
*inside* the image, and some images register with `dso=0` (libcrypto, 05
§2.1). Nodes registered with `dso=0` by the closing image cannot be
attributed — they survive until process-exit drain. Optional phase-2
improvement: in the `__cxa_atexit` intercept, when `x2==0`, stamp the node
with the caller image derived from `cpu.x[30]` containment (§6); the
process-exit drain (`dso_filter==0` = all) is unaffected. **`__cxa_finalize`
guest calls keep today's exact-match semantics** — `dlclose` uses the new
range drain additionally; do not change the intercept's meaning.

After draining: **leak everything** — segments stay mapped and in
`g_regions`, `g_guest_syms` keeps its (first-wins) entries, `LoaderSnap` and
`g_file` stay allocated. Consequences, all documented divergences accepted
for v1: `dlsym(RTLD_DEFAULT)` can still find a closed image's symbols;
guest pointers into the image remain dereferenceable (dyld close would
dangle them — TL being forgiving here has only ever helped); a later
`dlopen(same path)` revives the record (refcount 0→1, `state=LOADED`) and
returns the same handle **without re-running initializers** — the mapping's
state is whatever finalizers left, not fresh-process state.

Refcounting of `LC_LOAD`/main images: they start at 1 (the loader's hold);
a guest `dlclose` on them decrements but the image is never drained while
it is part of the startup closure — guard: if `img` was startup-seeded and
refcount reaches 0 via guest closes alone, still only drain-once and leak
(required to keep main's world alive). Simplest correct v1: startup images
get `refcount = INT_MAX/2` loader hold; guest close decrements harmlessly.
Pick one, implement, note it (§9 item 3).

---

## 6. `dlerror`, `dladdr`, and `dyld_image_*`

**`dlerror()`** — thread-local TL buffer (guest threads are host threads):

```c
static _Thread_local char tl_dlerr[512];
static _Thread_local int  tl_dlerr_set;
static void dl_set_error(const char *fmt, ...);   // vsnprintf, sets flag
// intercept: if set -> x0=(uint64)tl_dlerr, clear flag; else x0=0
```

POSIX requires the returned pointer to survive until the next `dlerror` /
`dlopen` / `dlsym` on that thread — a thread-local static satisfies this.
Every failure path in §3–§5 calls `dl_set_error`; host-fallback failures
copy the host `dlerror()` string in immediately (it is cleared by the next
host dl call). Intercepts for `dlerror` itself is what makes guest error
reporting work at all: without it, guest `dlerror()` is a host call into
host dyld state that knows nothing of our failures.

**`dladdr(addr, info)`** (small, completes the set): find the registered
image with `lo <= addr < hi`; fill guest `Dl_info` (`dli_fname` = `img->path`
— persistent allocation, never freed; `dli_fbase = img->actual`; `dli_sname`
= nearest export ≤ addr within the image, from `img->syms`; `dli_saddr` =
its addr), return 1. No containing image → return 0, leave struct untouched.
Write via `wr_mem`. Host addresses in a host-fallback image: guest passes
host pointers to `dladdr` only if it got them from host code — out of scope,
return 0.

**Caller-image derivation** (used by §3.2 loader-relative resolution,
§4 `RTLD_NEXT`, optional §5.1 stamping): the image whose `[lo,hi)` contains
`cpu.x[30]` (guest LR at the intercept). Registry scan is O(n_images) — fine.

**`dyld_image_count` / `dyld_get_image_*`**: once seeded (§2.3), answer from
the load-order list: count = list length (replaces `1+g_dep_images_count` —
keep them in sync or switch entirely; switching is cleaner and makes
dlopen'd images enumerable), name(i) = `path`, header(i) = `actual`,
slide(i) = `slide`. Index out of range → 0/`""` as today for header/slide.
Keep the existing index-0 fast paths semantically identical. This is a
two-line-shape change given the list; do it in the same commit (§9).

---

## 7. The OpenSSL provider walkthrough (05 §4.3, end to end)

Guest libcrypto (Model A, 05 §1.3) activates the `legacy` provider:

1. `OSSL_PROVIDER_load` (guest code) builds
   `$MODULESDIR/legacy.dylib` — compiled-in
   `…/Cellar/openssl@4/<ver>/lib/ossl-modules/legacy.dylib` (arm64 bottle
   prefix) or `$OPENSSL_MODULES`-relative — and calls guest `_dlopen`.
2. Intercept (§3): not a system libname → resolve. Absolute bottle path
   likely absent on the host; `find_guest_lib` falls through to recursive
   basename search under the brew root and finds the arm64 bottle copy
   (extraction tree) — probe says GUEST. (If only the host x86_64 copy
   exists, §3.7 host fallback fires with the mixing warning — the
   documented failure shape, not the expected one.)
3. `dep_phase1` maps `legacy.dylib`, registers `_OSSL_provider_init` into
   its per-image table *and* globally (global first-wins: a previously
   loaded provider's entry shadows it for binds/`RTLD_DEFAULT`, **not** for
   handle-scoped `dlsym` — the exact 05 §4.3-step-4 bug, fixed).
4. Closure: `legacy.dylib` depends only on libcrypto (registry hit,
   already bound) — no new loads. `dep_phase2` binds its imports:
   `_OSSL_*`/`CRYPTO_*` resolve guest-first to the interpreted arm64
   libcrypto (Model A consistency — the whole point of 05 §4.2).
5. Its `__init_offsets` entry runs via `run_guest_fn2` before return.
6. libcrypto calls `dlsym(handle, "OSSL_provider_init")` → per-image hit →
   guest VA → interpreted provider init with guest dispatch tables. ✓
7. `OSSL_PROVIDER_unload` → `dlclose(handle)` → range drain of the
   provider's `__cxa_atexit` nodes, mapping leaked, return 0. ✓

The built-in `default` provider needs no `dlopen` (05 §4.1) and is
untouched. `OPENSSL_MODULES=/nonexistent` → step 2 finds nothing → NULL +
dlerror → `OSSL_PROVIDER_load` returns NULL with a queued OpenSSL error,
default-provider algorithms keep working (05 §9 probe shape). ✓

---

## 8. Concurrency and reentrancy

Loader globals (`g_file`, `g_segs`, `g_slide`, `g_rpaths`, …) are
process-global and swapped by `snap_save`/`snap_restore`; two guest threads
dlopening concurrently would corrupt each other mid-phase. One lock:

```c
static pthread_mutex_t g_dl_lock;   // PTHREAD_MUTEX_RECURSIVE, init via pthread_once
```

Held across: registry lookup/insert, candidate resolution (rpath swap),
`dep_phase1`, closure loading, `dep_phase2` calls, initializer execution,
`dlclose` finalization, and the guest legs of `dlsym`/`dladdr`.
**Recursive** is load-bearing: an initializer running under the lock may
itself call `dlopen`/`dlsym`/`__cxa_atexit` (nested intercept on the same
thread re-enters via `run_guest_fn2` on that thread's `Cpu` — safe because
`run_guest_fn2` saves/restores `cpu` and the outer dlopen is in its
init-run phase, not mid-swap, when constructors execute; inner phase1/2
snap_save the then-current globals on their own stack frames).

Deadlock hygiene: fixed lock order **`g_dl_lock` → `g_imports_lock` →
{`g_atexit_lock`, `g_regions_lock`}**; never invert. `resolve_symbol` takes
`g_imports_lock` internally (binds, `RTLD_DEFAULT` leg) — always reached
with `g_dl_lock` already held on those paths, never the reverse. The
guest-handle `dlsym` leg takes only `g_dl_lock` (per-image scan, no
`guest_sym_add`). `run_guest_fn2` inside the lock may block on guest code
that waits for another thread's `dlopen` — dyld has the same serialization;
accepted.

Nesting depth: cap recursive guest-load depth (constructor → dlopen →
constructor → …) at 32; beyond → NULL + dlerror. Registry `LOADING` state
(insert before phase1 completes) is what makes self-`dlopen` from a
constructor return the in-progress handle instead of double-mapping;
document that dyld would deadlock or return NULL here — TL returning the
handle is a benign divergence.

---

## 9. Change list (all in `src/tl.c` unless noted)

1. **Per-image export sink.** `trie_walk`/`register_exports_current` take
   `GuestImage *img` (NULL = current global-only behaviour); append to
   `img->syms` when non-NULL, global `guest_sym_add` always. §2.2.
2. **`dep_phase1(path, img)`** fills `img->{actual,slide,lo,hi}` after
   `map_guest` (span computed as in `map_guest`); callers updated.
3. **Registry + seeding.** `GuestImage` (§2.1), load-order list,
   `guest_image_of()` / `guest_image_by_path()` / caller-derivation helpers.
   `run_mode` seeds main; `load_guest_deps` seeds deps, retains snaps
   (drop the `free`), sets states. Startup-hold refcount convention (§5)
   implemented here. `dyld_image_count`/`dyld_get_image_*` read the list (§6).
4. **Helpers.** `probe_mach()` (§3.2); bounded guest-string reader
   (`read_guest_cstr`); `dl_set_error` + thread-local buffer (§6);
   `drain_atexit_range()` (§5.1); `run_image_inits(img)` (§3.5, thin loop
   over `snap->inits` via `run_guest_fn2`); recursive `g_dl_lock` init (§8).
5. **Intercepts in `host_call_dispatch`** (adjacent to existing `dlsym`):
   `dlopen` (§3), `dlsym` rewrite (§4), `dlclose` (§5), `dlerror` (§6),
   `dladdr` (§6). Name matching is by stripped name (`_dlopen` → `dlopen`),
   same as all neighbours.
6. **Closure loader.** Runtime variant of the `load_guest_deps` BFS scoped
   to one dlopen subtree (§3.4): registry-aware, system-skip, reverse-order
   init execution, depth cap. Reuse `find_guest_lib` + probe (§3.2) for
   resolution; swap caller rpaths around `@rpath` expansion.
7. **Trace.** `g_trace_imports` lines for: guest load (path, actual, #syms,
   #inits), host fallback (+ mixing warning §3.7), registry hit, close/drain
   count, `RTLD_NEXT` fallback. `TL_DEBUG_INITS` parity for init lists.

Explicitly **not** changing: `resolve_symbol` semantics/cache, `load_file`,
`map_guest`, `apply_image_binds`, the `LC_LOAD` path's ordering or dedup,
`__cxa_finalize` intercept semantics.

---

## 10. Verification / acceptance

Fixtures are arm64 guest binaries built like the existing guest tests
(`make test` runs `guest-tests`; add fixtures there or as one-off builds):

1. **Basic round-trip.** Guest main `dlopen`s a helper dylib by absolute
   path, `dlsym`s a function and a data variable, calls/reads them,
   `dlclose`s (twice — refcount then final-close), re-`dlopen`s (same
   handle value, constructor **not** re-run — assert via a constructor
   counter export).
2. **Per-handle disambiguation.** Two provider-shaped dylibs exporting the
   same symbol name with different return values: `dlsym(h1)` / `dlsym(h2)`
   return the right one each; `dlsym(RTLD_DEFAULT)` returns the first-loaded.
3. **Miss discipline.** `dlsym(h, "nosuch")` → NULL, `dlerror()` → non-NULL
   string naming the symbol, second `dlerror()` → NULL. `dlopen("/nonexistent/x.dylib")`
   → NULL + dlerror, process alive, exit code preserved. Bare `dlopen` of a
   text file → NULL + dlerror.
4. **Finalizers.** Helper registers a `__cxa_atexit` node with its own DSO
   handle (and a second with `dso=0` from a nested call — document-only
   survivor) printing on finalize; `dlclose` to zero fires the first, in
   LIFO order, before `dlclose` returns 0.
5. **Nested dlopen.** Helper's constructor `dlopen`s a second dylib and
   calls into it; outer `dlopen` returns normally. Self-`dlopen` from a
   constructor returns the in-progress handle, no double-init.
6. **Host fallback.** `dlopen` of a host-only x86_64 dylib (e.g. a system
   lib not in `is_system_libname`'s list but with no arm64 slice in the
   file found)returns a host handle; `dlsym` on it finds the host symbol;
   `dlclose` returns host code. `dlopen("/usr/lib/libSystem.B.dylib")`
   takes the system shortcut and returns a host handle (never a guest map).
7. **Already-loaded.** Guest `dlopen`s (by path) a dylib that is also in its
   `LC_LOAD_DYLIB` closure: same handle family, constructor count stays 1,
   `dlsym` returns the startup copy's addresses (compare against a direct
   extern reference).
8. **OpenSSL (05 §8.2, the motivating case).** Arm64 guest linked against
   arm64 `openssl@4`: `EVP_MD_fetch("MD4")` (legacy-only) succeeds;
   `OPENSSL_MODULES=/nonexistent` → legacy load fails with queued OpenSSL
   error, SHA256 (default provider) still works; `TL_TRACE_IMPORTS=1`
   shows guest `legacy.dylib` load + per-handle `OSSL_provider_init`.
9. **Concurrency.** 4 guest threads racing `dlopen` of the same path and
   of two different paths: one mapping per path, constructors exactly-once,
   all handles equal per path, no deadlock (recursive lock; ASan clean).
10. **Registry surface.** `dlopen(NULL)` + `dlsym` finds a main export;
    `dyld_image_count` grows by closure size after a dlopen and
    `dyld_get_image_name(i)` names the new image; `dladdr` on a function
    in the dlopen'd image reports its path/base/symbol.
11. **Regression.** `make test` green; a multi-dep guest (existing fixtures)
    shows unchanged constructor order/output — the §2.2/§2.3 refactors are
    behaviour-preserving for the startup path.

---

## 11. Limitations and non-goals

- **Flat namespace retained.** `RTLD_LOCAL` unenforced, `g_imports` cache
  name-only (binds snapshot earlier resolutions), `RTLD_DEFAULT` reaches
  LOCAL and closed images' symbols. Two-level namespaces are a loader-wide
  redesign, out of scope.
- **No unload.** `dlclose` never unmaps; `FAILED` images are never retried.
  Memory growth is bounded by distinct dlopen'd files per process — fine
  for providers/plugins, wrong for hot-reload workloads (none known).
- **Initializer faults are fatal**, as at startup — no NULL-return path
  (§3.5). Same for a dlopen'd image whose `__mod_init_func` slots were
  somehow not bound (phase2 guarantees binds, so this is listing only).
- **`load_file` entry fallback** rejects imageless-`__text` dylibs in
  `dep_phase1` (→ NULL + dlerror). Rare for real providers/plugins.
- **Resolution gaps:** no `DYLD_LIBRARY_PATH`/`DYLD_FALLBACK_LIBRARY_PATH`,
  no arch-preference for fat files beyond arm64-or-host, hardlink dedup by
  realpath only, framework-bundle directory paths are a stretch item (§3.2).
- **`RTLD_NEXT` approximate** (§4); **dladdr** is guest-images-only (§6).
- Dynamic TLS (`__tls_get_addr` models) in dlopen'd images: whatever the
  startup closure supports today applies unchanged; dlopen adds no new
  TLS-block allocation. Guests whose constructors require dlopen-scoped
  TLS modules will fail the same way they would as `LC_LOAD` deps.
