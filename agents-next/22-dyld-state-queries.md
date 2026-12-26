# 22 — `_dyld_*` state queries + DLFCN hooks: beyond name/header/slide

| | |
|---|---|
| Agent | 22/50 — dyld state queries (`agents-next`) |
| Owns | Every `_dyld_*` / `__dyld_*` query and registration intercept, and the `dlopen`/`dlsym`/`dlclose`/`dlerror`/`dladdr` hook family, **except** the four basics already in `host_call_dispatch` (`dyld_get_image_name`, `dyld_get_image_header`, `dyld_get_image_vmaddr_slide`, `dyld_image_count`, `src/tl.c:956-971`, plus `NSGetExecutablePath` at `:949-955` — fixed up in §3.1, not re-specified) |
| Inputs | Loader state the contract says the guest may observe: per-image base/slide/path/segments/exports, actually-applied binds, initializer timing (`dep_phase1`/`dep_phase2`, `src/tl.c:2518/:2533`); Node-relevant loader-state items from `agents-node/06-v8-startup.md` §5 items 1, 15 and gap G7 (§1) |
| Output | An append-only guest-image registry (§2), dispatch tables for the query family (§3), add/remove-image callback discipline (§4), DLFCN handle semantics (§5), errno matrix (§6), placement rules (§7), verification (§8) |

**Decision in one paragraph:** replace the index-0-only special cases with one
append-only registry of *guest* images — main executable (index 0), load-time
guest dependencies in `dep_phase1` order, and later guest `dlopen`s — harvested
at map time before the `LoaderSnap` is restored/freed, and answer every query
from it. Host images (libSystem/libc++/libobjc/frameworks, bound flat via
host `dlsym`) are **never** registered and never counted: `_dyld_image_count`
today already counts `1 + g_dep_images_count` (`src/tl.c:968-971`) while
header/name/slide return `NULL`/`0` for every index > 0 — the count lies about
images the other three disown. Address-containment queries
(`_dyld_get_image_index_from_address`, header/image-containing-address,
`dladdr`) are answered against copied segment spans, not the VM region table
and never against host mappings. `_dyld_register_func_for_add_image` replays
all existing images synchronously at registration and fires for each later
guest `dlopen` after its binds and before its initializers; remove-image
callbacks are stored but never fired, because tl never unloads an image.
DLFCN becomes handle-aware: guest handles resolve only inside their own
image, `RTLD_DEFAULT` keeps today's global order minus the fake-success
`host_stub` fallback, and `dlerror` is a per-guest-thread tl-owned string.
All of this is intercepted **by stripped name in `host_call_dispatch` before
any host call** — trampolining any of it to host dyld hands interpreted guest
code x86_64 host headers, slides, and paths.

---

## 1. Why this exists: the 06-v8-startup loader-state items

`agents-node/06-v8-startup.md` names three loader-state obligations; this
spec discharges the dyld-query parts of all three (the rest — guest `mmap`,
TLS, signals — belongs to gaps G1–G3 there and is cross-referenced, not
duplicated):

| 06 item | Text (paraphrased) | Discharged here |
|---|---|---|
| §5 item 1 [E, partially done] | Fake dyld APIs: `_dyld_image_count`, `_dyld_get_image_header` (guest `__TEXT` base), `_dyld_get_image_name`, `_NSGetExecutablePath` (guest-visible argv[0] path in a guest buffer); "a stubbed `0` for a load-critical import is worse than a loud failure" | §2 registry, §3.1 index-generalised basics, §3.3 |
| §5 item 15 [E] | `dladdr` (crash/backtrace paths; startup-only on fatal errors): "return failure gracefully rather than stub-0 success" | §5.4 |
| §7 gap G7 | "dyld fake APIs + `_NSGetExecutablePath`; `getenv`/`environ` copy-out" | §3, §7 (copy-out/envp itself stays with the libc agent) |

Two scope facts from 06 shape the priorities (§9). Node 26 is a single
guest Mach-O with static libuv/ICU/OpenSSL and *system imports only*
(06 §5 item 1), so for Node bring-up the registry degenerates to index 0 and
this family's load-bearing rows are `_NSGetExecutablePath` (libuv
`uv_exepath`), index-0 correctness, containment/`dladdr` graceful failure,
and never answering a dyld query from the host. Everything multi-image —
dependency indices, guest `dlopen`, add-image replay — is for the general
guest corpus tl already loads: the dep-initializer closure
(`agents-node/02-dep-initializers.md`), OpenSSL legacy-provider guest
`dlopen` (`agents-node/05-openssl-init.md` §4.3, which explicitly requires
handle-scoped `dlsym` and a guest `dlopen` intercept), Node native addons,
and ObjC/Swift-style runtimes that register for add-image to discover
classes.

This spec supersedes two older statements for index > 0:
`agents-app/06-dyld-stubs.md` §4.1 ("1 guest image; else `NULL`") and
`agents-app/05-dyld-initializers.md` §6 ("TL loads exactly one guest
image"). Both predate multi-image dep loading; their per-symbol errno
discipline (preserve on query, `ENOENT`/`ENOSYS` where stated) is retained
and extended in §6.

## 2. Current state (verified in `src/tl.c`) and the registry to build

### 2.1 What exists today, and where it breaks

- **Basics, index 0 only** (`src/tl.c:956-971`, dispatch keyed on stripped
  import names): `dyld_get_image_name(0)` returns `(uintptr_t)g_guest_exec_path`
  — a host `strdup` pointer (`:2464` area / `run_mode` sets it from
  `realpath`); `dyld_get_image_header(0)` returns `g_guest_image_actual`;
  `dyld_get_image_vmaddr_slide(0)` returns the *main image's* `g_slide`;
  `dyld_image_count()` returns `1 + g_dep_images_count`. Any index > 0
  yields `NULL`/`0` from the first three but is counted by the fourth.
  `g_slide`/`g_image_actual` are per-current-image globals swapped through
  `LoaderSnap` (`snap_save`/`snap_restore`), so they describe whichever
  image is mid-load, not a queryable list.
- **No per-image record survives loading.** `dep_phase1` (`:2518`) maps a
  dep, registers its exports, saves a `LoaderSnap`, bumps
  `g_dep_images_count` (`:2527`); `load_guest_deps` later runs
  `dep_phase2` per snap (`:2533`, binds + post-bind init capture) and then
  **frees every snap** (`:2645`). After `run_mode` starts execution there
  is no retained base, slide, path, header pointer, segment list, UUID, or
  build version for any dep — index-generalised queries are unanswerable
  without new state. (The mappings themselves stay resident and the
  `LoaderSnap.file` buffers leak rather than free, so header pointers
  harvested while an image is current remain valid for process lifetime;
  the registry relies on exactly that, §2.3.)
- **`dlsym` ignores its handle** (`:1169-1175`): reads the name from
  `cpu.x[1]`, calls the global `resolve_symbol`, and on miss returns
  whatever `resolve_symbol` fell back to — `host_stub` (a callable address
  returning 0, `:243-246`), i.e. fake success where POSIX requires
  `NULL` + `dlerror`. There is no `dlopen`, `dlclose`, `dlerror`, or
  `dladdr` intercept at all: guest calls fall through to the generic host
  path, so a guest `dlopen` of an arm64 path reaches host dyld (wrong-arch
  failure or, worse, an x86_64 load whose code pointers then execute as
  guest code — `agents-node/05` §4.2), and guest `dlerror` reads/writes
  host-libSystem state that is not guest state.
- **Guest exports are global and first-wins** (`guest_sym_add` /
  `guest_sym_lookup`, hash table, `:183` area): no owner image. Two images
  exporting the same name collapse to the first registration in load
  order. That is an acceptable flat-bind model, but it cannot answer
  `dlsym(handle, …)` scoped to one image, nor `dladdr`'s nearest-symbol
  question per image. §5.2 fixes scoping by tagging ranges, without
  disturbing flat resolution.

### 2.2 The registry (one struct, append-only)

```c
typedef struct {
    char    *path;            /* guest-visible pathname, strdup'd, process lifetime */
    char    *install_name;    /* LC_ID_DYLIB, or path for the main executable       */
    uint64_t hdr;             /* slid mach_header_64* (== image base)               */
    uint64_t pref_base;       /* preferred __TEXT vmaddr of segment 0               */
    uint64_t slide;           /* hdr - pref_base, the applied slide                 */
    uint64_t dso_handle;      /* ___dso_handle value for this image (== hdr)        */
    uint32_t uuid[4];         /* LC_UUID, zero if absent                            */
    uint32_t sdk_version;     /* LC_BUILD_VERSION.sdk, encoded; 0 if absent         */
    uint32_t platform_version;/* LC_BUILD_VERSION.platform_version; 0 if absent     */
    int32_t  current_version; /* LC_ID_DYLIB current_version; 0 if absent           */
    uint64_t seg_lo[TL_MAX_SEGS], seg_hi[TL_MAX_SEGS]; int nsegs; /* containment spans,
                                     copied at registration (see below)              */
    int sym_lo, sym_hi;       /* [lo,hi) range in g_guest_syms owned by this image  */
    int refcount;             /* dlopen references; 1 for load-time images          */
    int flags;                /* TLIMG_MAIN | TLIMG_DEP | TLIMG_DLOPEN | TLIMG_CLOSED */
    /* init execution state lives with agents-node/02's per-image records;
       the registry only needs "initializers may have run" for §4 timing   */
} TlImage;
static TlImage *g_images; static int g_nimages, g_images_cap;
static pthread_mutex_t g_images_lock;   /* append + snapshot; NEVER held across a guest call */
```

Rules:

1. **Index = registration order, stable forever.** Index 0 is the main
   executable. Load-time deps append in `dep_phase1` call order — tl's BFS
   load order, which is dyld's *load* order, not its initializer order
   (the distinction `agents-node/02` §1.1 draws; queries observe load
   order). Guest `dlopen`s append at load time. Entries are never removed,
   reordered, or reused (`dlclose` leaks, §5.3), so a header pointer or
   index a cached callback holds can never dangle or alias a later image.
2. **Harvest while the image is current.** At each population point (§2.4)
   the loader globals (`g_hdr`, `g_image_actual`, `g_slide`,
   `g_image_pref_base`, `g_segs`/`g_nsegs`) describe exactly this image.
   Copy scalars and segment spans (`seg.vmaddr + slide`,
   `+ align_up(vmsize, 0x1000)`? — no: raw `[vmaddr+slide, +vmsize)`; see
   §3.2) into the registry before `snap_restore`/`free`. Walk the in-memory
   load commands from `hdr` for `LC_UUID` (0x1b), `LC_BUILD_VERSION`
   (0x32), `LC_ID_DYLIB` — `src/tl.c` currently parses none of these
   (`src/macho.h` has a UUID field, but tl.c's loader does not use it;
   the registry walk is ~15 lines over mapped, therefore guest-readable,
   header bytes). Malformed/truncated load commands (walk bounded by the
   first segment's span and by `sizeofcmds`): stop, zero-fill the rest —
   registration must never fail a load that mapping already survived.
3. **Spans are copied, not referenced.** `LoaderSnap.segs` are freed;
   segment *contents* stay mapped but snap bookkeeping does not. The
   registry owns its span list (`TL_MAX_SEGS` ≥ 16, covering the
   `g_segs[64]` loader cap with loud failure past it, §2.4 rule 5).
   `__PAGEZERO` (vmsize 0 at vmaddr 0) contributes no span.
4. **`dso_handle == hdr`** (per `agents-app/06` §3: equality-identified,
   never dereferenced; `__cxa_finalize` matching by it). Registry index is
   recoverable from a dso handle via containment of `hdr`, which §4.2 uses.
5. **Cap is loud.** Registry overflow (suggest cap 256 images — far above
   the ~40-lib nominal closure in `agents-node/02`) is a load-time fatal
   naming the image, never silent truncation (same policy as
   `agents-node/02` §4.5). Dep dedup already happens on install name +
   resolved realpath (`load_guest_deps` `loaded[]`); seed that set with
   the main executable's realpath so an upward-linked main is not
   registered twice (agents-node/02 §2.3/§4.4 — a double-registered main
   would corrupt every index).

### 2.3 Why harvested pointers stay valid

Guest segment mappings are never unmapped by tl (no guest unload path
exists; `dlclose` leaks by policy, §5.3), and `LoaderSnap.file` buffers are
leaked, not freed, at `:2645`'s `free(dep_snaps[i])`. So `hdr` and every
segment span remain dereferenceable for process lifetime. This is the
load-bearing assumption of the whole design; if a future unload agent adds
unmapping, it must tombstone registry entries (index frozen,
`TLIMG_CLOSED`, header queries → `NULL`) in the same change that frees.

### 2.4 Population points

| Point | When | Registry action |
|---|---|---|
| `run_mode`, after `map_guest(main)` and `g_guest_exec_path` set (`:2661` area), **before** `load_guest_deps` | Main image current | Append index 0: `path = g_guest_exec_path`, `flags = TLIMG_MAIN`, export range = `[0, g_nguest_syms)` after `register_exports_current()` |
| `dep_phase1`, after `register_exports_current()` (`:2525`), before `snap_restore` | Dep current, exports registered, binds **not yet applied** | Append with `flags = TLIMG_DEP`; `sym_lo = count before exports`, `sym_hi = count after`. Note: index exists (and count includes it) **before** its binds run — matching dyld, where an image is enumerable once loaded; add-image callbacks cannot exist yet to observe the half-bound window (§4.3) |
| Guest `dlopen` intercept (§5.1), after binds, before initializers | New image current | Append `TLIMG_DLOPEN`, `refcount=1`; fire add-image (§4.2); then run inits. Re-`dlopen` of a registered realpath: `refcount++`, no append, no fire |
| — | Host system images | **Never append.** `is_system_libname` (`:2558`) exclusion in `load_guest_deps` is mirrored here; host frameworks `dlopen`ed by tl itself (ObjC bridge) are host images and registering them would hand guests x86_64 headers |

`g_dep_images_count` is retired as the count source: `_dyld_image_count`
returns `g_nimages` under lock. (Keep the counter during transition and
assert equality in debug builds; do not leave two sources of truth.)

## 3. The `_dyld_*` query family

Dispatch keys below are the **stripped** names `host_call_dispatch` sees
(one leading `_` already removed by the trampoline layer). "Preserve" =
guest errno cell unchanged on success *and* failure (the agents-app/06
discipline: dyld queries report through return values/out-params, not
errno). Return values land in `x0`; the dispatch tail is the existing
`cpu.pc = strip_pac(cpu.x[30])` pattern.

### 3.1 Basics, index-generalised (fixes to the existing four)

| Stripped name | Behaviour → return | errno |
|---|---|---|
| `dyld_image_count` | `g_nimages` (§2.4) | preserve |
| `dyld_get_image_header(i)` | `i < g_nimages` → `g_images[i].hdr`; else `NULL` | preserve |
| `dyld_get_image_vmaddr_slide(i)` | in range → `g_images[i].slide` (signed `intptr_t` bits); else `0` | preserve |
| `dyld_get_image_name(i)` | in range → `g_images[i].path` (see lifetime note); else `NULL` | preserve |

Lifetime note (change from today): the returned string must live in
**guest-readable memory for process lifetime**. Today `g_guest_exec_path`
is a host `malloc`/`strdup` pointer returned raw (`:957`) — it happens to
work by identity mapping, but under the guest-VA registry of
`agents-node/06` gap G1 a host heap pointer is not a guest VA and guest
dereference faults. Registry `path` strings are therefore copied once into
tl-owned guest data (the same static guest-data page mechanism §5.5
defines for `dlerror`, or the guest arena once G1 lands) and the registry
stores the **guest** address; the host `strdup` is retained only for
tl-internal matching (dedup, diagnostics). Until G1 lands, returning the
host pointer into a registered region is the documented interim — but the
registry field is already a guest address, so G1 changes where strings are
allocated, not any query code.

`NSGetExecutablePath(buf, &size)` fix to the existing row (`:949-955`):
on success dyld **leaves `*size` unchanged** (SDK header;
`agents-app/06` §4.1); today `:953` overwrites it with `need`. Harmless
for callers that ignore it, wrong for callers that reuse the variable as a
capacity. Spec: success → copy path+NUL iff `*size > len`, return `0`,
`*size` untouched; too small (or NULL `buf`/`&size`) → return `-1`,
`*size = len+1` when `&size` is non-NULL. Source string = index-0
registry path. errno preserve.

### 3.2 Address → image (containment queries)

Containment test, one definition for all three rows:
`addr' = strip_pac(addr)`; image `i` contains `addr'` iff `addr'` lies in
any non-empty copied span `[seg_lo, seg_hi)` of `g_images[i]`. Segment
union, **not** the image's overall span: inter-segment gaps (alignment
padding, the `__PAGEZERO` hole) are mapped by nobody and must miss — a
function pointer, by contrast, always lands inside `__TEXT`. Linear scan
is correct here (≤ hundreds of images × ≤ 64 spans; the sparse-range
warning in `agents-node/06` §5 item 11 concerns terabyte VM reservations,
not image tables).

| Stripped name | Signature | Behaviour → return | errno |
|---|---|---|---|
| `dyld_get_image_index_from_address` | `uint32_t (const void *addr)` — **private** (not in SDK `dyld.h`; exported by libdyld, used by runtimes/crash reporters) | containing image index; miss → `UINT32_MAX` (`0xFFFFFFFF`). The sentinel is the contract: callers loop `for (i = 0; i < count; i++)` against it, and `_dyld_image_containing_address` is defined in terms of it | preserve |
| `dyld_image_containing_address` | `bool (const void *addr)` — deprecated public | index-from-address ≠ `UINT32_MAX` → `1`, else `0` | preserve |
| `dyld_get_image_header_containing_address` | `const mach_header* (const void *addr)` — deprecated public | containing → that image's `hdr`; else `NULL` | preserve |
| `dyld_bind_fully_image_containing_address` | `bool (const void *addr)` — deprecated public | containing → `1` (tl binds eagerly at load; nothing is partially bound afterwards); else `0` | preserve |

Argument validation: `addr == NULL` → miss row (`UINT32_MAX`/`0`/`NULL`),
not a fault — the test is pure integer comparison over copied spans, no
guest dereference occurs. `strip_pac` first so tagged/odd function
pointers (shared-cache style addresses tl already canonicalises at
`:1080` area) resolve; a miss after stripping is still a miss.

### 3.3 Remaining public/deprecated probes

| Stripped name | Behaviour → return | errno |
|---|---|---|
| `dyld_register_func_for_add_image` | §4 | preserve |
| `dyld_register_func_for_remove_image` | §4 | preserve |
| `dyld_shared_cache_contains_path(p)` | `0` always — forces the filesystem/`dlopen` path, which tl resolves itself; a `1` would claim a path exists inside a cache tl does not have (guest `stat`s it → `ENOENT` contradiction) | preserve |
| `dyld_present` | `1` | preserve |
| `dyld_launched_prebound` | `0` | preserve |
| `dyld_all_twolevel_modules_prebound` | `0` (hint only; tl binds flat) | preserve |
| `NSVersionOfRunTimeLibrary(name)` / `NSVersionOfLinkTimeLibrary(name)` | `-1`, the documented "not loaded/linked" sentinel — **never `0`** (0 would be read as version 0.0.0 of a loaded library). Optional refinement: match `name` against registered install-name basenames and return that image's `current_version` for runtime; link-time = main image's `LC_LOAD_DYLIB` entry if recorded. Tier 2; `-1` is correct for launch | preserve |
| `dyld_get_image_uuid(i)` family (private; `__dyld_get_image_uuid` in agents-app/05 §6) | Copy `g_images[i].uuid[16]` to caller's buffer; OOB → zero-fill the buffer. **Flag:** confirm exact exported signature against `libdyld.tbd` at implementation time before wiring — if the guest imports it, the import exists, and the copy semantics above are the only ones consistent with callers (crash reporters hashing images). Tier 2 | preserve |
| `dyld_get_sdk_version(i)` / `dyld_get_platform_version(i)` (private) | In range → registry encoded version from `LC_BUILD_VERSION`; else `0` | preserve |
| `dyld_get_shared_cache_range` / `dyld_get_shared_cache_uuid` / `dyld_is_pseudodylib` and similar introspection | `0`/`false` — semantically true: no guest shared cache, no pseudodylibs (agents-app/05 §6) | preserve |

`_dyldVersionNumber` / `_dyldVersionString` (data): bind to tl-owned
cells holding fixed constants, **not** host dyld's values (agents-app/05
§6) — guests version-gate on these, and the host's x86_64 dyld version
gates on the wrong runtime. Fixed-value detail is the implementer's;
the cells live in the §5.5 guest-data page.

### 3.4 Lookup-by-name family (bridge to §5)

| Stripped name | Behaviour → return | errno |
|---|---|---|
| `__dyld_func_lookup(name, &out)` (accept `dyld_func_lookup` after strip; also try the unstripped spelling) | Look up the name in tl's resolution order (§7.2): guest import stub / §3 cell / guest export / host trampoline target. Found → `*out` = that address (for dyld-family names, the tl dispatch stub address, §7.1), return `0`. Miss → `*out = NULL`, return `-1`. `out == NULL` → `-1`, no write. crt1 uses this to fetch `__cxa_finalize` (agents-app/06 §1 step 5) — that symbol must resolve to tl's wrapper, which this ordering guarantees | miss `ENOENT`; NULL `out` `EINVAL`; hit preserve |
| `dyld_lookup_and_bind(name, &addr, &mod)` (+ `_with_hint`, `_fully`) | Same lookup. Found → `*addr` = stub/cell/export address, `*mod = NULL`. Miss → `*addr = NULL`. Void return — out-params + errno are the only signals | miss `ENOENT`; hit preserve |

### 3.5 Registered-idle family (store, never fake-fire)

| Stripped names | Behaviour |
|---|---|
| `dyld_atfork_prepare` / `dyld_atfork_parent` / `dyld_atfork_child` / `dyld_fork_child`, `dyld_dlopen_atfork_*` (libdyld-private, agents-app/05 §6) | Append the guest callback address to tl's fork-hook table; return void. tl's own `fork` currently fails loudly (agents-node/06 §5 item 20), so these never fire today — but *storing* them matters: a guest `fork` implementation later must find them registered, and silently dropping a registration is exactly the fake-success this spec exists to prevent. Firing discipline belongs to the fork/signals agent |
| `objc_notify_register`-style rows (`dyld_objc_notify_register`, bulk `dyld_register_for_image_loads`, `dyld_images_for_addresses`) | `dyld_register_for_image_loads` → same list and replay as §4 add-image (it is the modern bulk spelling of the same registration). ObjC-notify and bulk-image introspection → store/return-none until guest ObjC exists (agents-app/05 §6); upgrade path is §4's registry, nothing new to build |

Any other unresolved `_dyld_*` import: return `0`/`NULL` + one trace line,
errno `ENOSYS` (agents-app/06 §4.5) — `0` is the correct "absent" answer
for a *probe*, and `ENOSYS` marks it as tl's answer, not dyld's silence.
The family is closed by §7.1: every name in §3–§5 is pre-registered for
dispatch, so this row is only for genuinely unknown private probes.

## 4. Add/remove-image callbacks

### 4.1 The dyld contract being reproduced

From SDK `dyld.h` (registration comment): during
`_dyld_register_func_for_add_image` the callback fires **once for every
existing image**; afterwards it fires as each new image is **loaded and
bound, initializers not yet run**. The remove callback fires after an
image's terminators (`__cxa_finalize` for its dso) and before unmapping.
Signature: `void (*)(const mach_header *mh, intptr_t vmaddr_slide)`.

### 4.2 Registration and replay

```
dyld_register_func_for_add_image(cb):          # x0 = guest cb address
    if cb == 0: return                          # ignore; errno preserve
    lock(g_imgcb_lock); append(cb); unlock      # no dedup (dyld calls a
                                                # twice-registered func twice)
    snapshot = copy(g_images) under g_images_lock
    for img in snapshot (index order): fire(cb, img.hdr, img.slide)
```

Firing = synchronous nested guest call via the existing
`run_guest_fn2(cb, hdr, slide)` (`:883`, the same mechanism
`pthread_once` and atexit draining already use from dispatch). Real dyld
calls the callback on the registering thread before returning; tl's
nested-call equivalent preserves that observable order without surrendering
dispatch state (`run_guest_fn2` saves/restores the whole CPU).

**Reentrancy — the one hard problem in this spec.** `run_guest_fn2` resets
`sp` to the top of a single shared handler stack (`:809` area): a callback
that itself causes another fire (registers a callback, or `dlopen`s a guest
image, whose fire nests a second `run_guest_fn2`) clobbers the outer
callback's stack frame mid-flight. Synchronous nested firing is therefore
only safe one level deep. Policy:

1. Track fire depth per guest thread (`_Thread_local int tl_imgcb_depth`).
2. Depth 0 → fire synchronously as above.
3. Depth > 0 (registration or `dlopen` from inside a callback) → **enqueue**
   `(cb, image)` pairs on a per-thread pending queue instead of firing;
   drain the queue when depth returns to 0, still inside the outermost
   dispatch that started the chain. Observable difference from real dyld:
   a nested registration's replay is deferred by one dispatch exit — no
   guest-visible query can observe the difference, because the registering
   callback returns into tl dispatch, not into guest code that could
   probe "has my callback fired yet" mid-replay. A callback that spins
   waiting for its own nested fire would deadlock — that program is
   already broken under real dyld's lock discipline; accept and document.
4. Snapshot semantics: replay iterates the image snapshot taken at entry
   and the callback list snapshot; registrations made *during* a replay
   append to the live list and take their own replay (step 3) — no
   callback ever fires twice for the same image, and none is skipped.
5. Locks (`g_images_lock`, `g_imgcb_lock`) are **never held across a guest
   call** — snapshot, drop, fire. A callback that queries
   `_dyld_image_count` re-enters dispatch and takes the locks; holding
   them would self-deadlock.
6. A callback that faults/exits the interpreter (nested `run_interp`
   returns fatal): `run_guest_fn2` currently discards the result. For
   image callbacks, propagate: diagnostic naming cb + image index, abort
   the dispatch (bring-up policy: a crashing image-notifier is a loud tl
   failure, §8). Do not silently continue the replay.

Remove-image: append `cb` to the remove list identically; **never invoke**
(tl never terminates or unmaps an image — `dlclose` policy §5.3). Stored
now so the unload agent inherits registrations instead of discovering
guests assumed them. `cb == NULL` ignored; errno preserve both spellings.

### 4.3 When images fire

| Event | Fire? |
|---|---|
| Load-time deps (`dep_phase1`/`dep_phase2`) | No callbacks can exist (no guest code has run; deps' own initializers run after all binds — a dep initializer registering gets the full replay at registration, which is the dyld-observable equivalent). If the list is somehow non-empty, firing is still correct-by-construction via the same path — do not special-case |
| Guest `dlopen` (§5.1) | Fire for the new image **after its binds are applied, before its initializers run**, to every registered add callback (snapshot). This ordering is why OpenSSL-provider and addon constructors can rely on notifiers having seen them — and why §5.1 inserts the fire between phase 2 and init execution rather than at append time in phase 1 |
| dlclose to refcount 0 | Finalizers run (§5.3); remove callbacks do **not** fire (image remains mapped/queryable — firing "removed" for a still-enumerable image would be a lie worse than silence). Documented divergence, revisit with unload support |

## 5. DLFCN hooks

All five names are dispatch intercepts (§7), never host passthrough for
guest handles. POSIX return/errno contract throughout: failures report via
return (`NULL`/nonzero) + `dlerror` string; **guest errno is preserved**
(dlfcn sets no errno — agents-app/06 discipline). Flags are Darwin values
(RTLD_LAZY 0x1, NOW 0x2, LOCAL 0x4, GLOBAL 0x8, NOLOAD 0x10, NODELETE 0x80,
FIRST 0x100).

### 5.1 `dlopen(path, mode)` → guest handle or host handle

1. **NULL path** → handle for image 0 (the main-program handle; `dlsym`
   on it resolves main-executable exports only).
2. **Already registered** (match by resolved realpath against registry
   `path`, the same identity `load_guest_deps` dedups on, seeded with
   main): `refcount++`, return existing handle. `RTLD_NOLOAD` on a hit
   returns the handle *without* the increment; on a miss returns `NULL`
   with `dlerror` — and under NOLOAD nothing is ever loaded, matched, or
   fired, even for a loadable file.
3. **New guest image**: path (absolute, `@rpath`/`@loader_path`/
   `@executable_path`, bare soname via loader dir + exec dir — reuse
   `find_guest_lib`, `:2581` area) resolves to an arm64 Mach-O file →
   load through the dep machinery: map → register exports →
   **registry append (§2.4)** → apply binds → **fire add-image (§4.3)** →
   run that image's initializers (post-bind capture, `dep_phase2` shape)
   → return handle. Initializers complete before `dlopen` returns
   (dyld contract; OpenSSL providers depend on it, agents-node/05 §4.3).
   `RTLD_LAZY` vs `RTLD_NOW` is moot: tl binds eagerly always (documented
   divergence, same as agents/06 lazy-binds-eagerly). `RTLD_GLOBAL`/
   `RTLD_LOCAL`: register the image's exports into the flat guest-sym
   table either way (tl's bind model is flat; LOCAL scoping of *future
   binds* is a loader change out of scope here) — but `dlsym` scoping
   (§5.2) is per-handle regardless.
   Caller-image note: `@loader_path` means the *calling* image's dir.
   Derive caller index from the return address (`strip_pac(cpu.x[30])`
   → containment, §3.2) — the same lookup RTLD_SELF needs. Fallback when
   the return address is in no guest image (host callback re-entering):
   main executable.
4. **Host/system path** (libSystem, frameworks, `is_system_libname`):
   host `dlopen` passthrough, but the returned handle is **wrapped**:
   keep a tl-side table `host_handle → host ptr` and return a tagged
   synthetic handle from the same validity domain as guest handles, so
   `dlsym`/`dlclose`/`dladdr` can route by tag without guessing pointer
   provenance. (Unwrapped host handles also work today because guest code
   treats them opaquely — but `dlsym(RTLD_NEXT)` arithmetic and
   guest-handle/host-handle collision checks in §5.2 need the tag.
   Tier 2: ship guest-only first, wrap when a host-passthrough guest
   `dlopen` is observed.)
5. **Failure** (absent file, wrong arch, malformed Mach-O, bind fatal):
   for absent/wrong-arch/malformed → return `NULL`, set `dlerror`
   (§5.5), **no registry append, no fire, no partial exports**. This is
   the OpenSSL contract (agents-node/05 §4.2): provider-load failure must
   surface as a guest error return, never a tl fatal and never a
   fake-success handle. A bind failure inside an otherwise loadable image
   is a loader fatal (same as load-time deps) — it indicates a broken
   guest binary, not a runtime condition.

### 5.2 Handles and `dlsym(handle, name)`

Handle encoding: **guest handle = the image's `hdr` value with bit 0 set**
(tagged; header pointers are page-aligned, host `dlopen` handles are
16-aligned malloc pointers, and RTLD_* are tiny negatives — all disjoint,
and validity is always re-checked by registry scan, never by trusting the
tag). `RTLD_DEFAULT (-2)`, `RTLD_NEXT (-1)`, `RTLD_SELF (-3)`,
`RTLD_MAIN_ONLY (-5)` keep their values.

| Handle | Resolution |
|---|---|
| Guest handle (tagged, in registry) | **This image's exports only** (`[sym_lo, sym_hi)`), name tried as-is then with/without one leading `_` (exports are registered under both spellings; lookup must still be range-bounded). Miss → `NULL` + `dlerror`. This is the mandatory fix over today's handle-ignoring global lookup (`:1169`): two provider modules exporting `OSSL_provider_init` must not collapse (agents-node/05 §4.3 step 4) |
| `RTLD_DEFAULT` | Today's global order (§7.2), **minus the `host_stub` fallback**: miss → `NULL` + `dlerror`. For dyld/DLFCN-family names, return the tl dispatch stub address (§7.1) so address-taken works. Host-passthrough results (host function addresses) are returned as-is — guest code calling them re-enters through the trampoline layer as today |
| `RTLD_SELF` | Caller image (return-address containment, §5.1 step 3) exports only |
| `RTLD_MAIN_ONLY` | Image 0 exports only |
| `RTLD_NEXT` | Tier 2: search order starting after caller image, registry order then host default. Until implemented, alias to `RTLD_DEFAULT` and trace-log once (documented divergence; NEXT from a flat-bound guest is rare outside interposition) |
| Invalid/unknown handle | `NULL` + `dlerror` ("invalid handle") |

Name length: read via `rd_mem` byte loop as today, bounded (today's 255
caps silently — a longer symbol truncates to a wrong lookup; spec: bound
4096, longer → miss + `dlerror`, never truncated success).

### 5.3 `dlclose(handle)`

- Guest handle: `refcount--`; on reaching 0 run `__cxa_finalize(dso)` for
  that image via the existing filtered drain (`drain_atexit_filtered`,
  `:895` — its `dso` argument is exactly the registry `dso_handle`), mark
  `TLIMG_CLOSED`, return `0`. **Mapping and registry entry leak by
  policy**: no unmap, no index reuse, remove callbacks do not fire (§4.3).
  The image stays enumerable — a deliberate, documented divergence (real
  dyld removes it); the alternative (firing remove for a live image) lies
  about memory that guest code may still hold pointers into.
- Host-passthrough handle (when §5.1 step 4 wrapping exists): host
  `dlclose`, return its result mapped to 0/nonzero.
- Unknown handle: return nonzero + `dlerror`.

### 5.4 `dladdr(addr, info)` → 1/0

Fill the guest `Dl_info` (32 bytes: `dli_fname`, `dli_fbase`, `dli_sname`,
`dli_saddr`) at the guest address in `x1`, all writes via `wr_mem`:

1. `addr' = strip_pac(addr)`; caller `info == NULL` → return `0` (no write).
2. Containment (§3.2) hit in image *i*: `dli_fname = g_images[i].path`
   (guest address, §3.1 lifetime rule), `dli_fbase = g_images[i].hdr`,
   `dli_sname`/`dli_saddr` = nearest export in *i* with `saddr ≤ addr'`
   (scan the image's export range; symbols are not sorted — linear scan
   over the range is fine at image scale, or sort once at registration;
   if none ≤ addr' — address precedes the first export — `sname = NULL`,
   `saddr = NULL`). Return `1`.
3. Miss (no guest image): return `0`. Spec choice: **zero all four fields**
   on miss rather than leaving them untouched — deterministic for guests
   that read the struct regardless of return (crash paths do), and no
   conforming caller depends on untouched-on-miss. This satisfies
   agents-node/06 §5 item 15 ("failure gracefully rather than stub-0
   success"): 0 with a zeroed struct, never a fake host-image answer.
   Tier-2 allowance: for an address inside a *host-passthrough* image
   (a host function pointer the guest obtained via `dlsym` and now
   interrogates), falling back to host `dladdr` is permitted — `dli_fname`
   will name the host x86_64 library (documented divergence, crash-reporter
   cosmetic only). Guest addresses must never take this path.
4. `dli_sname` points at the export's name string: export names today are
   host `strdup`s in `g_guest_syms` — same guest-address problem as §3.1
   names. Spec: `dladdr` copies the nearest symbol's name into a
   per-thread guest scratch buffer (§5.5) and points `dli_sname` there
   (valid until next `dladdr`/`dlerror` on that thread — the usual
   caveat; dyld's own strings are effectively immortal, but tl's scratch
   is the honest interim until exports gain guest copies).

### 5.5 `dlerror()` and guest-data lifetimes

Per-guest-thread state: `char *tl_dlerror_msg` (host buffer, tl-owned) +
a guest-readable copy in a **tl guest-data page**: one (or a few)
loader-registered pages, `add_region`ed at startup before first guest
instruction, holding in fixed slots: per-thread `dlerror` strings,
`_dyldVersionNumber/String` cells, `_dyld_all_image_infos` (below), and
the registry path strings of §3.1. Page-per-thread for `dlerror` when
thread count grows is an optimisation; v1: slots indexed by a small
guest-thread id, overflow → reuse slot 0 with trace (dlerror is
diagnostic, never load-bearing). Semantics: first `dlerror` after an
error returns the string and clears; with no pending error returns
`NULL`. The returned pointer is the guest copy's address. Host-side
`dlerror()` (tl's own `dlsym` failures during resolution) is a different
universe — never surface it to guests verbatim (host paths/arch strings);
compose tl messages (`"dlopen: <path>: file not found"` shapes).

`_dyld_all_image_infos` (data symbol, `dyld_private.h` struct
`{ uint32 version; uint32 infoArrayCount; dyld_image_info *infoArray; … }`):
if a guest imports it, bind the GOT slot to the guest-data cell holding a
tl-built copy: `version = 1`, `infoArrayCount = g_nimages`, `infoArray` →
guest array of `{mach_header*, vmaddr_slide, imageFilePath*}` triples
rebuilt on each registry append (or filled to capacity at startup for
load-time images and extended — simplest correct v1: rebuild the array
contents in place under `g_images_lock` on append; readers are crash
paths that tolerate the dyld-documented raciness). Tier 2 — no known
bring-up guest imports it; the row exists so such an import binds a
correct-shaped cell instead of host dyld's (`_dyld_all_image_infos` is
the one dyld data symbol guests *do* dereference).

## 6. errno matrix

| Class | Preserve guest errno | Set guest errno |
|---|---|---|
| All §3.1–3.3 queries (incl. containment miss, OOB index, `NSGetExecutablePath` both outcomes) | ✔ | — |
| §3.4 lookup-by-name: hit | ✔ | — |
| §3.4 miss / NULL `out` | — | `ENOENT` / `EINVAL` |
| §3.5 registrations (add/remove/atfork) | ✔ (incl. NULL cb) | — |
| Unknown `_dyld_*` probe (§3.5 tail) | — | `ENOSYS` |
| DLFCN (§5): all failures | ✔ — error conveyed by return + `dlerror` only | — (except a host-passthrough `dlclose`/`dlopen` that itself fails: still preserve; `dlerror` carries the text) |
| §4 callback firing | Guest code the callback runs may set errno legitimately — that is guest behaviour, not tl's; tl's own fire machinery (snapshot, queue) must not touch the cell | — |

Initial state: main guest thread errno cell starts 0 (agents-app/06 §5 —
unchanged premise). Every row above is written against the *guest* cell
(`guest_errno[tid]` / `___error` cell), never host `errno`; host calls
underneath (host `dlopen` passthrough) copy host→guest **never** for this
family, because the family's contract is return-value reporting.

## 7. Placement in tl

### 7.1 Dispatch registration (address-taken must work)

Intercepting by name in `host_call_dispatch` covers the `bl` import path.
It does **not** cover a guest that takes the address of `_dyld_*`/`dlopen`/
`dlsym`/`dladdr` (stores it, compares it, calls through a table) or obtains
it via `dlsym(RTLD_DEFAULT, …)` / `__dyld_func_lookup` and calls indirectly:
the indirect target must be a tl stub whose pc maps back to the import name
(the `import_name_for_pc` + tagged-pc path in `run_interp`). Therefore:

- At loader init, pre-register every name in §3–§5 as a tl import whose
  `fn` is a single synthetic stub sentinel (distinct from `host_stub`),
  so `resolve_symbol`'s cache-first check (its `g_imports` scan) returns
  the sentinel for these names **before** any host `dlsym` can resolve
  host dyld's real `_dyld_image_count` etc. into the guest's GOT.
- Dispatch order in `host_call_dispatch`: dyld/DLFCN family checks sit
  with the existing basics block (`:949-971`) and the existing `dlsym`
  check (`:1169`), i.e. before the generic `tl_host_call` tail. A family
  name must never reach the tail: reaching it means registration missed a
  name — fail loudly in debug (`ENOSYS` row, §3.5 tail), not host-call.
- `resolve_symbol`'s `host_stub` fallback (`:243-246`) must gain a
  family guard: a §3–§5 name arriving there is a registration bug → trace
  + `host_stub` only as last resort, never silent success. (Moving the
  guard into `resolve_symbol` is preferable to auditing every caller.)

### 7.2 Resolution order consulted by §3.4 / §5.2 `RTLD_DEFAULT`

Unchanged from today, stated once for the lookup rows to reference:
1. tl family stubs / §3 cells (this spec, plus pre-main libc probes) —
   by construction §7.1's pre-registration;
2. guest exports (flat, first-wins hash) via the existing both-spellings
   lookup;
3. cached `g_imports` entry (a previous bind of the same name);
4. host `dlsym` over libSystem handles / `RTLD_DEFAULT` (existing
   candidate/remap logic) — **except** family names, which step 1 has
   already claimed;
5. miss → `NULL` + `dlerror` (DLFCN) or `ENOENT` (§3.4). The
   `dyld_stub_binder` special case and eager-bind policy are untouched.

### 7.3 What does *not* change here

Segment mapping/binding (`dep_phase1/2`, agents-node/02 scheduling),
guest-VA allocation for the strings above beyond the §5.5 page (G1),
`__cxa_finalize` draining, fork/signal virtualisation (06 G3), and TLS
(`_tlv_atexit`/`_tlv_bootstrap` imports stay with the TLS agent — noted
only because they share the `dyld.h` header and the guest-data page must
not be confused with TLS blocks).

## 8. Verification

1. **Index coherence fixture** (guest main prints, native-compared):
   build main + two guest deps; assert `count == 3`,
   `header/name/slide(i)` match each image's `__mh_execute_header`, its
   path as loaded, and its applied slide for all `i`; `header(99) == NULL`
   with errno preset to 42 still 42; `slide(99) == 0`; `name(99) == NULL`.
   (Today this fails on every `i > 0` — the regression this spec fixes.)
2. **Containment fixture:** for each image, address of a known function →
   correct index/header/`image_containing == 1`; address in an
   inter-segment gap, in `__PAGEZERO`, NULL, and a host heap pointer →
   `UINT32_MAX`/`0`/`NULL`. `bind_fully…(guest fn) == 1`,
   `(host ptr) == 0`.
3. **Registration replay fixture:** guest registers an add-image callback
   from an initializer of dep A (already-loaded images exist); assert the
   callback receives exactly indices `[0..count)` in order, correct
   header+slide each, before the registering initializer returns.
   Callback registers a *second* callback (reentrancy): second replay
   correct, first callback not re-fired, no stack corruption (outer
   callback's locals intact after nested replay returns). Callback calls
   `_dyld_image_count`/`_dyld_get_image_name` mid-fire: correct answers,
   no deadlock.
4. **DLFCN fixture:** guest `dlopen`s a second copy of a dep by absolute
   path and by `@rpath`: same handle both times (identity), `dlsym`
   scoped (symbol only in that image resolves; symbol only in main →
   `NULL` + `dlerror` text, errno preserved); `RTLD_DEFAULT` finds a host
   libSystem symbol; `dlopen(missing)` → `NULL` + `dlerror`, second
   `dlerror()` → `NULL`; `RTLD_NOLOAD` on unloaded path → `NULL` with
   image count unchanged and no add-image fire; `dlclose` to zero runs
   the image's `__cxa_finalize` (destructor prints) while the image
   remains enumerable (§5.3 policy asserted, not assumed).
5. **Guest `dlopen` ordering fixture:** addon-style image whose
   initializer asserts its add-image callback already fired (flag set by
   callback) — pins §4.3 binds→fire→inits order. OpenSSL-shaped variant:
   two provider `.dylib`s exporting the same init symbol; `dlsym` per
   handle returns each image's own (agents-node/05 §4.3 step 4).
6. **`dladdr` fixture:** for a dep function and a data export: correct
   `fname`/`fbase`, nearest symbol ≤ address, `sname` string readable;
   host-heap address → `0` + zeroed struct; `info == NULL` → `0`.
   Node-shaped crash-path check: `dladdr` in a fatal handler returns 0
   cleanly, no host-image answer (06 §5 item 15).
7. **Node bring-up gates** (agents-node/06 §8 milestones, dyld slice):
   `TL_TRACE_IMPORTS=1 tl-run node --version` and `-e ''` show zero
   host-dyld answers (no x86_64 header/slide ever returned), `count == 1`
   for the single-image Node binary throughout, and
   `_NSGetExecutablePath` writes the guest path with `*size` unchanged on
   success (short-buffer call returns `-1` + grown `*size`).
8. **Trace gate:** `strings` on the dispatch table / a unit list of the
   §3–§5 names fed through the registrar asserts every name lands on a tl
   stub — none reaches `dlsym(RTLD_DEFAULT)` or `host_stub` (the §7.1
   invariant, mechanically checked like agents-app/06 §7.1's crt1 check).

## 9. Priorities (against Node 06 milestones)

| Tier | Rows | Why |
|---|---|---|
| **P0** — Node **--version / first-JS** (06 §8 milestones 1–3) | §3.1 index-0 + count honesty for the single-image case; §3.2 miss semantics; §5.4 `dladdr` miss = 0/zeroed; `NSGetExecutablePath` `*size` fix; §7.1 family pre-registration (so no Node import of e.g. `dyld_get_image_header` can bind host dyld through lazy resolution) | Node consults these during Phases 0–1 (06 §5 items 1, 15); a host answer or fake success corrupts startup silently |
| **P1** — general guests / providers / addons | §2 registry (dep population), §3.2 full containment, §5.1–5.3 guest `dlopen`/`dlsym(handle)`/`dlclose`, §5.5 `dlerror` | Dep closure of ordinary guests (agents-node/02), OpenSSL `legacy` provider (agents-node/05 §4.3), Node native addons |
| **P2** — runtimes/introspection | §4 add/remove callbacks + reentrancy queue, §3.3 uuid/sdk/version refinements, §3.5 atfork storage, `_dyld_all_image_infos`, `RTLD_NEXT`/`RTLD_SELF` precision | ObjC/Swift discovery, crash reporters, sanitizers; no Node-startup dependency |

Assumption stated plainly: image indices follow tl's BFS load order, not
real dyld's. Guests must not depend on absolute indices beyond 0 (dyld
itself only documents 0 = main); anything stronger is already
guest-portable-by-accident. If a corpus guest is found to depend on
dep indices matching native dyld, that is a load-order change in
`load_guest_deps`, not a query-layer change — the registry is the seam
that makes it a one-place fix.
