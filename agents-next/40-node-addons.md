# 40 — Native Node addons (`.node`): guest `dlopen` intercept, N-API entry, symbol scope

| | |
|---|---|
| Agent | 40/50 — node addons spec |
| Owns | Loading arm64 `.node` Mach-O dylibs at runtime under `tl`: the guest `dlopen`/`dlclose`/`dlsym`/`dlerror`/`dladdr` intercept surface, a persistent image registry to hang it on, per-image symbol scope for the new image's binds, and the NA-gate ladder. Design only — no code in this document's diff. |
| Inputs | `agents-node/17-npm-cli.md` (add-on-free `npm --version` path, §3; post-M3/M4 parking of everything spawning/loading extra, §5–§7), `agents-node/02-dep-initializers.md` (dyld initializer order this reuses at runtime), `agents-node/20-integration-plan.md` (M-gates/risks), `agents-next/42-worker-threads.md` §8.3 (`.node` in a worker is the loader's general gap, not a worker gap), `src/tl.c` as read: `resolve_symbol` (:202), `guest_sym_lookup/add` (:173–197), `register_exports_current` (:2422), `scan_tlv_image` (:2440), `apply_image_binds` (:2468), `LoaderSnap`/`dep_phase1`/`dep_phase2` (:2480–2557), `load_guest_deps` (:2607), `host_call_dispatch` (:948, `dlsym` at :1169). Line numbers are this working tree — the import/loader block is an active conflict zone, cite by name when implementing. |
| Output | This design. Acceptance is the gate ladder in §8. |

**Decision in one paragraph:** a `.node` addon is an arm64 Mach-O dylib
that guest Node loads with its own guest libuv `uv_dlopen` — i.e. a guest
`dlopen(path, flags)` call into libSystem that `tl` intercepts in
`host_call_dispatch` (exactly as `dlsym` is intercepted today), loads as a
new guest image through the existing `dep_phase1`/`dep_phase2` machinery,
runs its initializers on the calling guest thread, and hands back a handle.
`tl` never calls the addon's entry point and never fabricates a Node/N-API
environment: guest Node then `uv_dlsym`s `napi_register_module_v1` (N-API
addons) or `node_register_module_v1` (legacy addons) on that handle and
calls it with guest pointers, and every `napi_*`/`v8::` call the addon
makes back resolves guest-first into the already-loaded guest libnode —
coherent because there is one address space and one guest V8. What is
actually new work is everything around that sentence: an image registry
(today's loader state is startup-only globals plus a snap/restore dance),
handle-aware `dlsym` (today's ignores the handle and never returns NULL),
scoped bind resolution for the new image with a hard deny-list against
host fallback for `napi_`/`node_`/`uv_`/`v8` symbols, and failure paths
that return NULL + `dlerror` where guest Node expects a catchable JS
throw — never a `tl` process exit.

---

## 1. What a `.node` load actually is (guest side, unchanged by `tl`)

1. **JS `require('…/foo.node')`** → Node's CJS loader `.node` extension
   handler → `process.dlopen(module, filename)` (guest Node C++,
   `src/node_process_methods.cc` if you are diffing sources).
2. **`ProcessDlopen`** → libuv `uv_dlopen(filename)` → guest libuv →
   **guest libSystem `dlopen`** — the `tl` intercept point (§4). libuv
   passes `RTLD_LAZY` on POSIX (re-verify against the pinned bottle's
   libuv at gate NA0; the design below does not depend on it beyond §5.3).
3. Back in guest Node: `uv_dlsym(handle, "napi_register_module_v1")`.
   Hit → N-API addon: Node builds the `napi_env` for the current
   isolate/context, creates the `exports` object, calls
   `napi_value (*)(napi_env, napi_value)` — guest code calling guest
   code.
4. Miss → `uv_dlsym(handle, "node_register_module_v1")`. Hit → legacy
   (NAN/`NODE_MODULE`) addon: the symbol is a **data** pointer to a
   `node_module` struct (`nm_version`, `nm_flags`, `nm_dso_handle`,
   `nm_filename`, `nm_register_func`, …). Guest Node reads the struct
   fields from guest memory, does its version/context-aware checks
   (mismatch → catchable `ERR_DLOPEN_FAILED`, guest-side), and calls
   `nm_register_func(exports, module, …)`.
5. Both missed → guest Node throws `Error: Module did not self-register`.
   Note step 3-miss is the *normal* path for every legacy addon, so a
   `dlsym` miss on `napi_register_module_v1` must be a silent NULL (§6),
   not an error log.

The addon itself was built (node-gyp / CMake / prebuild) as
`-undefined dynamic_lookup`: its imports of `napi_*`, `node_*`, `v8::*`
(C++ mangled), often `uv_*`, are **undefined symbols with flat-namespace
binding**, resolved by dyld at dlopen time against the main executable's
exported scope — concretely the bottle's `libnode` dylib (which carries
the `napi_*` implementations) plus its startup dependencies. Its
`LC_LOAD_DYLIB` closure is normally just libSystem/libc++ (host-provided
under `tl`, as for every image today), except addons that bundle deps
(`@rpath/libdep.dylib` next to the `.node`), which §4 step 5 handles.

| Claim | Verdict |
|---|---|
| `tl` must synthesize `napi_env`/`exports`, or call `napi_register_module_v1` host-side | ❌ False and fatal (§7). The env wraps the *guest* isolate; a host x86_64 napi implementation would dereference guest V8 pointers with the wrong pointers/ABI. `tl` only makes the symbol findable. |
| Addon `napi_*` calls need a host napi shim | ❌ False. They resolve guest-first to guest libnode (§5) — same as every other guest→guest call `tl` already interprets. |
| A `.node` is a new kind of image for the loader | ❌ False. It is a dylib with no `LC_MAIN`; `load_file`'s `__text` fallback already admits it. The work is *when/who* loads it (runtime, scoped), not a new parser. |
| Wrong-arch / missing-symbol addons should fail the `tl` process | ❌ False. Guest Node is written to turn `dlopen` NULL into a catchable JS throw; NA6 gates exactly that. Process-death on a bad `dlopen` would make `try { require(…) } catch {}` unusable — the most common real-world shape (wrong prebuild downloaded). |
| `npm --version` needs any of this | ❌ False (`agents-node/17` §3: pure JS, early exit before command loading). Addons enter only via user `require()` and, post-17-M4, via `npm install` lifecycle scripts fetching/building native deps — which additionally needs 17-§5.3's spawn work, owned there, not here. |

## 2. What exists today (verified in `src/tl.c`)

- **No `dlopen`/`dlclose`/`dlerror`/`dladdr` intercept.** A guest call to
  any of them falls through `host_call_dispatch` to the generic host call
  with the host libSystem function pointer from `resolve_symbol`. For
  `dlopen("…/foo.node")` that means the *host* `dlopen` on an arm64 file:
  host dyld refuses (incompatible architecture), returns NULL, guest
  libuv surfaces a misleading host-flavoured error. Worse, `dlopen` of a
  bare library name/path that *does* exist host-side would load host
  x86_64 code into the `tl` process on guest say-so. The intercept in §4
  must precede the generic path and never fall through on failure.
- **`dlsym` intercept exists (:1169) but is handle-blind**: it ignores
  `x0`, calls `resolve_symbol(buf)`, and returns the shared `host_stub`
  (non-NULL, returns 0) on a miss instead of NULL. §6 replaces it.
- **Flat, first-wins, guest-first resolution** (`resolve_symbol`):
  import-name cache → `_tlv_bootstrap` special → `guest_sym_lookup`
  (global hash over *all* images' exports, both `_`-spellings) → host
  `dlsym` (libSystem candidates incl. the `stat$INODE64` remap,
  `RTLD_DEFAULT`, then `g_libhandles`) → `host_stub`. This is the correct
  startup semantics and the substrate §5 builds on — with two runtime
  hazards: host fallback will happily bind a host `napi_*` if one ever
  appears in the `tl` process (§5.2), and stub results are cached by name
  (:248), so a symbol missed before its defining image loads stays
  stubbed forever (§5.4).
- **Loader state is startup-shaped**: singleton globals
  (`g_file`, `g_segs[]`, `g_slide`, `g_image_actual`, …) swapped via
  `LoaderSnap` in `dep_phase1`/`dep_phase2`; `load_guest_deps` BFS-loads
  the main image's closure once, caps snaps at 64 / loaded names at 128,
  collects initializers into flat arrays (`g_dep_inits[512]`, per-image
  `inits[256]`), runs them before `LC_MAIN`. Nothing records image
  identity, path, exports range, or load order — `dyld_image_count`
  returns `1 + g_dep_images_count` and the by-index dyld queries answer
  only index 0 (:956–980). A runtime load needs all of that (§3).
- **Binds are applied eagerly and ordinal-blind**: classic bind streams
  ignore `SET_DYLIB_ORDINAL*`/`SPECIAL_IMM` (:437–439), chained fixups
  ignore the import's library ordinal. For the common `.node` shape
  (flat `dynamic_lookup`) that is *correct*; for bundled-dep addons it is
  a documented superset (§5.5).
- `run_guest_fn2` (:883) — save `Cpu`, run guest fn on the shared
  `g_handler_stack` with `x30=0`, restore — is the existing vehicle for
  calling guest callbacks from host context (comparators, `pthread_once`
  inits, TLV inits). §4.6 decides where addon initializers do and don't
  use it.

## 3. `GuestImage` registry (structural prerequisite, NA1)

One append-only registry, backfilled at startup, appended at every
runtime load. This replaces "count" bookkeeping without changing startup
behaviour: registry order **is** dyld image order — index 0 is the main
executable, then startup deps in the order `dep_phase1` mapped them,
then runtime images in dlopen-completion order.

```c
typedef enum { IMG_LOADING, IMG_LOADED, IMG_CLOSED } ImgState; // CLOSED: refcount 0, memory retained (§4.7)
typedef struct {
    char    *canon_path;   // realpath() of the file; "" for the main image if unknown
    char    *install_name; // LC_ID_DYLIB / as-loaded spelling, for dlerror text
    ImgState state;
    int      refcount;
    unsigned load_flags;   // first-load flags (RTLD_GLOBAL promotion is sticky, §4.3)
    int      is_global;    // exports entered in the global flat hash
    LoaderSnap *snap;      // persistent; owns/drives the leaked g_file buffer — never freed in v1
    uint64_t pref_base, actual, slide;  // lo/actual/slide from map_guest
    uint64_t range_lo, range_hi;        // whole reservation, for dladdr/caller lookup
    SymEnt  *exports; size_t nexports;  // per-image {char *name; uint64_t addr;} (§5.1)
    int     *deps; size_t ndeps;        // registry indices of LC_LOAD closure (non-system)
    int      init_done;
    uint64_t atexit_dso;                // == actual, key for __cxa_finalize filtering
} GuestImage;
```

- **Handle = `(uint64_t)(GuestImage *)`** (dyld handles are likewise
  pointers to per-image records). Validation is by *registry membership
  scan* (pointer equality against live records) before any dereference —
  a forged/corrupt handle from guest memory then yields NULL + `dlerror`,
  never a host crash. Records are never freed in v1 (process-lifetime
  leak per distinct dlopened path; bounded by `MAX_IMAGES`, suggest 512,
  loud failure past it). `IMG_CLOSED` records stay in the registry so a
  stale handle is distinguishable from a forged one, and so by-index
  dyld enumeration stays stable.
- **Startup backfill**: `run_mode`/`load_guest_deps` create records for
  the main image and each dep as phases complete, copying
  `pref_base/actual/slide`, the snap pointer (today's dep snaps are
  freed at `load_guest_deps` exit — stop freeing, transfer ownership),
  and an exports slice (below). `g_dep_images_count` then becomes
  `registry_count − 1` during transition, then disappears.
- **Per-image exports** (`SymEnt` array) are populated by generalising
  `register_exports_current` to take the image: walk the trie into the
  image's array (both `_` spellings, as today); *iff* the image is
  global-scope, also `guest_sym_add` into the existing global hash
  (preserving today's first-wins flat semantics and `MAX_GUEST_SYMS`
  behaviour for startup). Local-scope images skip the global hash — that
  is the whole of `RTLD_LOCAL`. Registration happens in phase 1, before
  the image's own binds (as today), so self-imports resolve.
- The load-order/dedup key is `canon_path` (realpath, as
  `load_guest_deps` already does for candidates). Hardlink aliases are a
  documented v1 miss (§9).

## 4. The `dlopen` intercept

Placed in `host_call_dispatch` beside `dlsym`, matched on the *name*
(`dlopen`, `dlclose`, `dlerror`, `dladdr`) before any generic call.
Guest string arguments are read with the bounded `rd_mem` loop style of
the existing `dlsym`/`sysctlbyname` intercepts. **Every failure returns
NULL/false with `dlerror` set (§6.3); this path never calls `exit` and
never forwards to host `dlopen`.**

Flags (Darwin `<dlfcn.h>` values — verify against the host SDK at
implementation time and hard-code those):

| Bit | Name | `tl` treatment |
|---|---|---|
| 0x1 | `RTLD_LAZY` | default mode; missing-symbol rule §5.3 |
| 0x2 | `RTLD_NOW` | missing non-weak symbol fails the load (§5.3) |
| 0x0 / 0x8 | `RTLD_LOCAL` / `RTLD_GLOBAL` | scope of this image's exports (§3, §5.1) |
| 0x10 | `RTLD_NOLOAD` | registry hit → handle+refcount, no load; miss → NULL, no load, no `dlerror` (dyld probes with this) |
| 0x80 | `RTLD_NODELETE` | refcount floor 1 at `dlclose` (§4.7) |
| — | unknown bits | ignore (dyld is lenient; guest frameworks pass future bits) |

Algorithm:

1. **Path.** `x0 == NULL` → return the main image's handle, refcount++
   (`dlopen(NULL)` = self, POSIX). Else read the string (bounded 4096,
   unterminated → fail). Relative paths resolve against the process cwd
   (guest `chdir` is host `chdir` under `tl` — identity, no translation).
   Canonicalise with `realpath()`; failure → NULL,
   `dlerror("dlopen(<path>, …): no such file or directory")`-style text
   (exact wording is guest-visible only through Node's wrapping; keep
   the path and reason in it).
2. **Registry hit** (by `canon_path`, any state except `IMG_LOADING`
   from another loader — see step 5): refcount++, promote to global if
   the new flags say `RTLD_GLOBAL` and it wasn't (`guest_sym_add` its
   exports now, first-wins; already-bound importers are unaffected, as
   in dyld). `IMG_CLOSED` hit resurrects: state → `IMG_LOADED`,
   refcount 1, **initializers are not re-run** (memory was never
   unmapped; re-running `__mod_init_func` would double-register — the
   documented divergence from dyld, §7). Return handle.
3. **Create record** (`IMG_LOADING`, refcount 1), then load under the
   **loader lock**: a recursive `pthread_mutex_t g_loader_lock`
   (recursive because an initializer may itself `dlopen`, §6.4).
   Lock ordering is `g_loader_lock` > `g_imports_lock` — state it in a
   comment at both sites; `resolve_symbol` already takes
   `g_imports_lock` internally, so runtime loads hold loader→imports,
   and nothing takes them in the other order. The dyld by-index
   intercepts (§6.5) also take `g_loader_lock` briefly, closing the
   snap-dance race window for readers of `g_slide`-family globals;
   other guest threads merely executing guest code never touch those
   globals. `phase1` (today's `dep_phase1`: snap-save, `load_file`,
   `map_guest`, register exports, snap-save to record) runs for the
   addon, then recursively for each non-system `LC_LOAD_*_DYLIB` dep
   resolved via existing `find_guest_lib` (`@rpath`/`@loader_path`/
   `@executable_path` expansion against the *loading image's* rpaths —
   via its snap, not the startup globals; root argument = the startup
   root saved at `run_mode`, `loader_dir` = the loading image's dir).
   Depth cap 16 and an `IMG_LOADING` placeholder per in-flight path
   break dependency cycles (back-edge binds resolve against the
   already-registered phase-1 exports; init order ignores the back-edge,
   mirroring `agents-node/02` §1.1). Weak deps (`LC_LOAD_WEAK_DYLIB`)
   that don't resolve are skipped; `is_system_libname` deps are
   host-provided and never guest-loaded (existing rule). A non-weak
   dep that doesn't resolve → **fail the whole dlopen**, `dlerror`
   naming the missing dep (NA7).
4. **Arch/format gate** (inside `load_file`, already): non-Mach-O,
   32-bit, or fat-without-arm64 → NULL + `dlerror("… incompatible
   architecture …")`. A fat `.node` with an arm64 slice loads that slice
   — the common prebuild shape. This gate is also the security boundary:
   host x86_64 dylibs can never be guest-`dlopen`ed into the process.
5. **Phase 2** per new image, deps-first: `apply_image_binds` **variant
   taking the image** (§5 resolver instead of bare `resolve_symbol`),
   then `scan_tlv_image` generalised to stamp the record's index as the
   TLV `image_id` (today's monotonic counter is equivalent; keep the
   counter, just call it per image under the snap), then collect
   initializers exactly as `dep_phase2` does (`LC_ROUTINES_64`,
   `__mod_init_func` pointers *after* binds, `__init_offsets`).
   Scope for deps loaded in step 3: closure-local (visible to the addon
   and its sub-deps via the dep graph, §5.1) unless already global.
6. **Initializers**, deps-first DFS post-order over the new-image dep
   graph (load-command order), skipping images with `init_done` set —
   `agents-node/02`'s decided order, applied to the runtime closure
   rather than the startup one. Run each on the **calling guest
   thread** with the `run_mode` pattern (save `Cpu`; `pc=init`,
   `x30=0`, keep current `sp` 16-aligned; `run_interp`; restore) —
   *not* `run_guest_fn2`'s shared `g_handler_stack`, which is a single
   global stack and corrupts if two guest threads initialise
   concurrently or nest (the loader lock serialises dlopens, but a
   pool thread calling `run_guest_fn2` for a comparator during another
   thread's addon init is exactly the `agents-next/42` §5.4 audit
   surface; addon inits also legitimately expect the dlopen-ing
   thread's stack). A new `run_guest_init2(fn, a0, a1) -> rc` returning
   the `run_interp` code replaces the current `(void)` discard: clean
   return (`pc==0`) → continue; otherwise the image is marked
   `IMG_CLOSED`, `dlerror` set ("initialiser failed"), NULL returned —
   with the honest caveat that a hard guest fault inside `run_interp`
   still exits the process via `tl`'s fault handler in v1 (faults are
   not catchable JS errors, cf. 42 §5.3 WK4; only *clean* failures and
   load errors are).
7. **Publish**: state `IMG_LOADED`, `init_done=1` for the closure,
   unlock, return handle. Guest Node's `uv_dlsym` now finds the entry
   symbols (§6).

`dlclose(handle)` (§6.2 for handle validation): refcount--; at zero
(rules: floor 1 if `RTLD_NODELETE` was ever passed for this image) →
run `__cxa_finalize(actual)` semantics via the existing
`drain_atexit_filtered(actual)` (nodes registered by guest
`__cxa_atexit` carry their dso handle, `tl.c` `atexit_push`), mark
`IMG_CLOSED`, return 0. **Memory, regions, exports and TLV state are
retained for the process lifetime** — guest code may hold function
pointers, Node contexts may hold per-context registrations
(context-aware addons), and unmapping under a live interpreter is the
one unforgiving operation here. Node itself never truly unloads addons
(a `require.cache` eviction + re-require is just step 2's hit path), so
this matches practice. Stale-handle `dlsym` after close-to-zero →
NULL + `dlerror` (record found, state checked).

## 5. Symbol scope for the new image's binds

### 5.1 Resolution order (per undefined symbol of image `I`)

| # | Scope | Source | Notes |
|---|---|---|---|
| 1 | Self | `I`'s per-image exports | phase-1 registered (step 3) |
| 2 | Dep closure | exports of `I`'s transitive non-system deps, DFS load-command order, first wins | superset of two-level binding (§5.5); collision with a *different* address → `TL_TRACE_IMPORTS` warning naming both images |
| 3 | Global flat | existing `guest_sym_lookup` over `g_guest_syms` — main executable, startup deps, previously loaded `RTLD_GLOBAL` images | this is where `napi_*`/`v8::`/`uv_*` from libnode/libuv must hit; both `_` spellings as today |
| 4 | Host | existing `resolve_symbol` host path (libSystem candidates + remap, `g_libhandles`) | **only if not deny-listed (§5.2)**; covers `malloc`, `pthread_*`, libc++ (`_ZNSt…`), libobjc, `__cxa_*` — the established startup model, no new rule for addons |
| 5 | Missing | §5.3 matrix | weak → 0; deny-listed → fail; `RTLD_NOW` → fail; else stub |

Step 2 staying out of the global hash is what makes `RTLD_LOCAL`
meaningful: a later unrelated image importing the same name does *not*
see a local image's export (NA4). Step 3 before step 4 is today's
guest-first rule, preserved.

### 5.2 Deny-list (host fallback forbidden)

After stripping one leading `_`, these prefixes never resolve host-side,
even if `dlsym(RTLD_DEFAULT)`/`g_libhandles` in the `tl` process could
produce a hit: `napi_`, `node_`, `uv_`, `_ZN2v8`, `_ZN4node` (v8/node
C++ mangled), `v8_` (C API). Rationale: a host hit here is never the
right answer — the guest implementation is the only one that can touch
the guest isolate/loop — and binding it silently corrupts state instead
of failing the load where the error is diagnosable. A deny-listed miss
fails the `dlopen` (§5.3) with the symbol named. (Verify at NA0 that
the pinned libnode's exports trie actually contains the `napi_*` set —
if the bottle's libnode is stripped of an export trie, the contingency
is registering defined external `LC_SYMTAB` symbols per image in phase
1; that decision is NA0's, not a redesign.)

### 5.3 Missing-symbol matrix

| Bind kind | Rule |
|---|---|
| Weak bind (`weak_bind` stream / chained weak import) | slot = 0, as today |
| Deny-listed (§5.2), non-weak (or weak? — non-weak only; weak deny-listed → 0) | **fail dlopen**, `dlerror("Symbol not found: _<name>")` |
| `RTLD_NOW`, any non-weak miss | **fail dlopen**, same `dlerror` shape |
| `RTLD_LAZY` (Node's mode), other non-weak miss | bind `host_stub`, count it on the image, one loud `TL_TRACE_IMPORTS` line per symbol; load proceeds (today's startup tolerance — eager binding makes true lazy failure impossible without a dyld-stub-binder machine, §7) |

### 5.4 Cache poisoning fixes (required by runtime loads, invisible at startup)

`resolve_symbol` today caches *every* outcome by bare name in
`g_imports`, first-match wins — correct only while the image set never
grows. Two changes, both in the scoped resolver's path:

1. **Never cache a stub/missing result.** A symbol missed now may be
   provided by an image loaded later; caching `host_stub` poisons that
   name process-wide. (Change in shared `resolve_symbol`: skip the
   `g_imports` append when `fn == host_stub` on the unresolved path.
   Costs a re-resolution per call site for permanently-missing symbols
   — they were never resolvable anyway.)
2. **Provenance before cache.** Scoped resolution checks scopes 1–3
   *before* consulting the `g_imports` cache, and only a host-provenance
   cache hit may short-circuit scope 4. (Add a `prov` byte —
   `HOST`/`GUEST`/`STUB` — to `Import`; startup binds keep using
   `resolve_symbol` unchanged, where scopes 1–3 collapse to today's
   global hash.) Without this, image A's early host/stub binding of
   `foo` would shadow image B's later global `foo` for image C.

### 5.5 Two-level namespace limitation (accepted, documented)

Chained and classic binds encode a library ordinal; `tl` ignores it
today and §5.1 step 2 is closure-flat instead. For the dominant
`.node` shape (`-undefined dynamic_lookup`, ordinal 0/flat) flat *is*
the specified semantics. For bundled-dep addons with real two-level
binds, a name collision between sibling deps could bind the wrong
image's symbol — detected (step-2 warning) but not prevented. Plumbing
the ordinal later (chained imports carry a `lib` field; classic streams
carry `SET_DYLIB_ORDINAL*`) is a named follow-up, not v1 scope.

## 6. `dlsym` / `dlerror` / `dladdr` / dyld image queries

### 6.1 `dlsym(handle, name)` — handle-aware, NULL on miss

Read `name` as today. Then, by handle:

| Handle | Search |
|---|---|
| `0` (`RTLD_DEFAULT`) | global flat scope (§5.1 step 3, load order) → host libSystem path (§5.1 step 4, deny-list applies) |
| `(void*)-1` (`RTLD_SELF`) | the *calling* image: registry entry whose range contains the return address (`strip_pac(cpu.x[30])` at dispatch entry — `host_call_dispatch` still has the live `Cpu`), then its dep closure, then global |
| `(void*)-2` (`RTLD_NEXT`) | approximate as global flat after the caller (documented approximation; no gate depends on interposition) |
| valid `GuestImage*` | image's own exports → its dep closure exports. **Not** the global hash (that is what `RTLD_DEFAULT` is for) |
| anything else | NULL + `dlerror("dlopen handle is invalid")` — membership scan first, never dereference |

Miss in any row → **NULL + `dlerror("…undefined symbol: <name>…")`**, replacing
today's never-NULL stub return. Behaviour-change risk, stated plainly:
guest startup code that `dlsym`s an optional symbol and proceeded on a
stub-0 return value will now see NULL — which is what the same code sees
natively, and what libuv's `uv_dlsym` is built around. Startup gates
(17-M1…M3) are the regression check (§8, NA0 note). Successful hits
return the guest address (function *or* data — `node_register_module_v1`
is data; the trie doesn't distinguish and neither do we, matching
`guest_sym_add` today), both `_` spellings tried.

### 6.2 `dlclose`

Per §4.7: validate by membership, decrement, `drain_atexit_filtered`
at zero, mark `IMG_CLOSED`, retain memory. Invalid handle → -1 +
`dlerror`. Guest `uv_dlclose` callers (Node on module teardown paths)
get honest POSIX-shaped answers throughout.

### 6.3 `dlerror`

`_Thread_local char *tl_dlerror_buf`; setters `strdup` a formatted
message (replacing/freeing the old); the intercept returns the buffer
pointer (host-heap pointers are guest-readable — identity addressing,
same trick as `dyld_get_image_name` returning `g_guest_exec_path`) and
clears it, so a second `dlerror()` returns NULL until the next error,
per POSIX. libuv `strdup`s the result immediately, so lifetime only
needs to cover until the next dl* call on that thread.

### 6.4 Reentrancy

`dlsym`/`dlopen` from inside an addon initializer, or a second
`dlopen` from a libuv pool thread while the main thread holds the
loader lock: registry-hit path takes the recursive loader lock and
returns immediately; a genuine concurrent *load* of the same path
blocks on the lock, then takes the hit path — initializers run exactly
once, on the first caller's thread (dyld serialises the same way). The
`IMG_LOADING` record is visible to the membership scan during its own
load so nested `dlsym(own_handle)` resolves against phase-1 exports.

### 6.5 dyld image enumeration upgraded to the registry

`dyld_image_count` → registry size. `dyld_get_image_name(i)` →
`canon_path` (index 0: `g_guest_exec_path`, unchanged);
`dyld_get_image_header(i)` → record `actual` (the mapped `__TEXT`
base, where the copied mach_header sits); `dyld_get_image_vmaddr_slide(i)`
→ record `slide` (index 0 keeps today's `g_slide` answer — must equal
record 0's). All take `g_loader_lock` (§4.3). `_dyld_register_func_for_add_image`:
store callbacks (guest addresses, small fixed array); invoke each via
`run_guest_init2(cb, header, 0)` after a successful runtime load.
Deliberate v1 deviation: no retroactive call for already-loaded images
at registration time (dyld does call back for those) — no known
consumer in the Node closure needs it; add if a gate proves otherwise.

`dladdr(addr, &info)`: find the record whose
`[range_lo, range_hi)` contains `addr` (caller-image lookup in §6.1
reuses this); fill guest `dl_info {fname, fbase, sname, saddr}` at
their Darwin offsets (4×8 bytes — verify at implementation): fname =
`canon_path` (record-owned, stable), fbase = `actual`, sname/saddr =
nearest own-export ≤ addr (linear scan; `NULL`/0 if none — a `__text`
address in the main image legitimately finds libnode's nearest export
only if libnode is its own record, which startup backfill guarantees).
Return 1, or 0 with `info` untouched if no image contains `addr`.
Without this, addons locating their own bundle path via `dladdr` on a
function pointer get host `dladdr` answers about the `tl` binary.

## 7. Explicitly rejected designs

| Design | Why rejected |
|---|---|
| Forward guest `dlopen` to host `dlopen` (today's fall-through, "fixed" by better error text) | Host dyld cannot load arm64 addons into the x86_64 `tl` process at all; and a host-path hit would execute unchecked host code. The arch gate (§4.4) only exists on the intercept path. |
| Host-side N-API: fabricate env/exports in `tl`, call `napi_register_module_v1` natively | There is no host implementation to call — the only napi implementation present is guest libnode, whose C++ entry expects a guest isolate. A fabricated x86_64 env is a type-confusion machine. |
| Fork + `exec tl-run <node>` per addon, or a second loader process | Destroys the single address space every napi/v8 pointer assumes (cf. 42 §6 process-per-worker rejection); addons are in-process by definition. |
| Real `dlclose`: unmap, purge regions/exports/TLV | Guest/function pointers and Node per-context registrations outlive any single close; unmapping under a live interpreter risks wild execution. Retain-and-mark (§4.7) matches Node's own never-unload practice. |
| Keep `dlsym`-miss → `host_stub` | Breaks the legacy-addon probe (§1 step 3–4: NULL on `napi_…` is control flow, not failure) and every `if (!sym)` guard in guest libraries. |
| True lazy binding (defer misses to first call via a stub-binder) | A dyld-stub-binder interpreter machine is a subsystem; v1's bind-`host_stub`-and-count (§5.3) preserves today's startup tolerance with loud accounting. |
| Pre-scan & preload all `.node` files at startup | `require` paths are data-dependent (package.json `main`/`exports`, arch-named files); only the `dlopen` call knows the path. |
| Exact two-level (ordinal) binding in v1 | §5.5: flat is correct for `dynamic_lookup` addons; ordinal plumbing is follow-up work triggered by a demonstrated sibling-collision, not speculation. |

## 8. Gate ladder (NA0–NA8)

Prerequisite: `agents-node/17` M3 (`npm --version`) green — guest Node
running is the substrate, per 17 §7. Fixture addons are built once,
host-side, with the host clang cross-compiling arm64 (the `tl` guest
arch; `tl` translates execution, not toolchains — building addons
*guest*-side via node-gyp is out of scope, §9):

```sh
clang -arch arm64 -dynamiclib -undefined dynamic_lookup -o fix.node fix.c   # minimal N-API fixture, hand-declared napi prototypes
```

NA0 also verifies on the pinned bottle: `nm -gU` on libnode contains
`napi_*` exports (§5.2 contingency check), libuv's dlopen flags, and
re-runs 17-M1…M3 unchanged (the §5.4/§6.1 behaviour changes are the
regression surface). Timeouts generous (interpreter, 17 §7); a hang is
failure, a slow pass is not. Every gate runs ×3 identical.

| Gate | Command / fixture | Expected | Proves |
|---|---|---|---|
| **NA0** static + regression | `tl-info` on fixture `.node` (arm64 slice, undefined `_napi_*` listed); 17 M1/M2/M3 re-run | info sane; M1–M3 outputs byte-identical | Loader admits entry-less dylibs today; §5.4/§6.1 changes didn't regress startup; libnode export-trie assumption (§5.2) holds |
| **NA1** dlopen without Node | arm64 guest fixture (tests-src pattern): `dlopen("libfix.dylib", RTLD_NOW)`, `dlsym("fix_add")`, call → prints `42`; then `dlopen(missing)` → NULL + `dlerror` printed; `dlopen(x86_64.dylib)` → NULL, process alive | `42`, error strings, clean exit | §4 steps 1–7 minus Node: registry, phase1/2 runtime, binds, inits, arch gate, error surface — bisectable with zero V8 variables |
| **NA2** ★ N-API smoke | fixture addon exports `answer()` → `42` via guest `napi_create_int32`; `tl-run "$N" -e 'console.log(require("<…>/fix.node").answer())'` | `42`, exit 0 | The headline: require → guest `uv_dlopen` → intercept → load → guest `uv_dlsym("napi_register_module_v1")` → guest-called entry → addon→libnode `napi_*` guest-first calls |
| **NA3** legacy entry | fixture exporting a `node_register_module_v1` struct whose register fn sets `exports.answer`; require it; *bisect partner*: NA1-style guest fixture reads the struct's `nm_version`/`nm_register_func` fields directly | `42` via require (or struct fields sane at minimum if bottle headers unavailable for the fixture build) | Data-symbol `dlsym`, §1 step 4, silent NULL on the napi probe |
| **NA4** scope | guest fixture: `dlopen(libg.dylib, RTLD_GLOBAL)` exporting `helper()`; `dlopen(addon_needs_helper.dylib, RTLD_NOW)` loads and calls it; repeat with `RTLD_LOCAL` (fresh process): addon `dlopen` fails, `dlsym(RTLD_DEFAULT,"helper")` NULL | exact values / exact failure per mode | §5.1 steps 2–3, §3 local-vs-global, `RTLD_NOW` matrix row |
| **NA5** refcount/close | guest fixture: dlopen twice → same handle; init-counter global == 1; `dlclose` once → `dlsym` still works; to zero → stale-handle `dlsym` NULL+`dlerror`; re-dlopen → same handle, init counter still 1, calls work; clean exit | exact counter/handle assertions | §4.2/§4.7: hit path, retain-on-close, no re-init |
| **NA6** Node error surface | `tl-run "$N" -e 'for(const p of ["<x86_64>.node","<missing-napi>.node"]){try{require(p)}catch(e){console.log("caught:",e.code||e.message.split("\n")[0])}} console.log("alive")'` | two `caught:` lines, then `alive`, exit 0 | §4 failures are catchable JS throws (wrong-arch, deny-listed missing symbol), never process death — the `try{require}catch` shape real apps use |
| **NA7** bundled dep + init order | `addon.node` with `LC_LOAD_DYLIB @rpath/libdep.dylib`, `LC_RPATH @loader_path`; dep's `__mod_init_func` sets a global its export returns; addon's `answer()` returns it; variant with dep deleted | exact value; missing-dep variant: `require` throws, `alive` sentinel | §4.3 closure load + `find_guest_lib` runtime reuse, §4.6 DFS init order, non-weak dep failure |
| **NA8** stretch (non-gating) | real arm64 prebuild addon from an npm package fetched host-side (small N-API one preferred); `require()` inside an eval `worker_threads.Worker` (42's substrate) | prints fixture's value / exact worker output | Third-party reality check; worker-thread `dlopen` (§6.4). Failure here files follow-ups, doesn't block NA2 |

**Bisect kit if NA2 hangs** (each step adds exactly one §1 layer):

```sh
TL_TRACE_IMPORTS=1 tl-run "$N" -e 'require("<…>/fix.node")'
#   no dlopen line                       -> guest Node/libuv path before intercept (17 territory, check M2/M3 still green)
#   dlopen entered, no load              -> path/realpath/arch gate (§4 steps 1-4); dlerror text is on the JS error
#   loaded, binds stall/warn             -> scoped resolver (§5): TL_TRACE_IMPORTS names each symbol's provenance
#   init counter (NA5 fixture) stuck     -> §4.6 runner / loader lock reentrancy
#   require returns, answer() crashes    -> addon->libnode napi_* binding (§5.1 step 3): which image provided each napi_*?
```

## 9. Work list (ND1–ND7 by gate, not by file) and open risks

| ID | Change | Gate |
|---|---|---|
| ND1 | `GuestImage` registry (§3): records, handle-by-membership, startup backfill (main + deps, transfer snap ownership, stop freeing dep snaps), per-image exports arrays, `canon_path` dedup | NA1, NA0 regression |
| ND2 | `dlopen`/`dlclose` intercepts + flags/path/arch handling (§4 steps 1–4), recursive `g_loader_lock` with stated lock order, snapshot-dance reuse for runtime loads | NA1 |
| ND3 | Runtime closure load: recursive dep phase-1 via `find_guest_lib` against per-image snaps (§4.3), weak/system rules, depth cap | NA1, NA7 |
| ND4 | Scoped binds (§5): resolver order, deny-list, missing-symbol matrix, `prov` byte + no-stub-cache in `resolve_symbol`, image-parameterised `apply_image_binds` variant | NA2, NA4, NA6 |
| ND5 | Initializer runner `run_guest_init2` on the calling thread (§4.6), DFS post-order over the new closure, clean-failure → NULL+`dlerror` | NA1, NA7 |
| ND6 | `dlsym` rewrite (§6.1), `dlerror` (§6.3), `dladdr` (§6.5), registry-backed dyld enumeration + add-image callbacks | NA2–NA5 |
| ND7 | `dlclose` retain semantics (§4.7): refcount, NODELETE floor, `drain_atexit_filtered(actual)`, `IMG_CLOSED` | NA5 |

Prerequisites owned elsewhere (verify state at NA0, don't redesign):
startup loader phases and init ordering decisions (`agents-node/02`),
guest TLS/`scan_tlv_image` per image (`agents-node/11`),
`__cxa_atexit` dso capture (already in `tl.c`), guest-first host-call
dispatch substrate (`agents-node/03`, `src/tl.c` `host_call_dispatch`).

Open risks / fixture-checks:

1. **libnode export surface** (§5.2): if the pinned bottle's libnode
   lacks a usable export trie for some `napi_*` the fixture needs, NA2
   fails at step 3 with a deny-list `dlerror` — diagnosable by design.
   Contingency (symtab-derived exports) is scoped there, not pre-built.
2. **`g_handler_stack` sharing** (§4.6): pre-existing, but addon inits
   widen the window (initializers calling comparators/`pthread_once`
   callbacks on other threads). NA5's churn variant is the probe; a
   per-thread handler stack is the known fix if it bites.
3. **Snap-global race window** (§4.3): mitigated by lock-ordered dyld
   readers, not eliminated for every future reader of loader globals.
   The durable fix is per-image loader state (no globals to swap) — a
   refactor ND1 should approach opportunistically but not block on.
4. **arm64e / pointer-auth addons**: chained-fixup auth formats are
   partially handled today (`apply_chained` formats 1/9/12); an addon
   whose stubs carry PAC requires `strip_pac` on every guest→addon
   entry — audit at NA2 with a `-arch arm64e` fixture variant if the
   toolchain produces one; loud undef (126) is the failure, never
   silent corruption.
5. **Weak-framework addons** (`LC_LOAD_WEAK_DYLIB` AppKit etc.):
   system-lib skip + host framework path (`try_msgsend` substrate)
   covers the common shape; an addon hard-importing a framework symbol
   with no host counterpart binds `host_stub` under `RTLD_LAZY` — NA8
   territory.
6. **node-gyp from source** will not work guest-side (no guest
   compiler; host clang emits x86_64 by default) — prebuilt arm64
   addons (prebuild-install flow under `npm install`, post-17-M4) are
   the supported supply line, and wrong-arch downloads fail cleanly
   per NA6. Documented limitation, not a bug.
7. **Version drift**: §1 mechanics are stable across Node majors; the
   pinned bottle (v26-class per 17 §1) decides details — NA0 re-checks
   `uv_dlopen` flags and the entry-symbol names against the actual
   bottle binary before NA2 is judged.

## 10. References

- Node.js: `process.dlopen` / `Module._extensions['.node']`
  (`lib/internal/modules/cjs/loader.js`), `ProcessDlopen` +
  `napi_register_module_v1`/`node_register_module_v1` lookup
  (`src/node_process_methods.cc`, `src/node_api.cc`, `src/node.cc`),
  `node_module` struct + `NODE_MODULE`/`NODE_MODULE_INIT` macros
  (`src/node.h`, `src/js_native_api.h` / `node_api.h`), N-API docs
  ("Running a native addon" — entry-point contract, context-aware
  registration).
- libuv: `uv_dlopen`/`uv_dlsym`/`uv_dlclose` POSIX shapes
  (`src/unix/dl.c`) — the guest call surface §6 mirrors.
- Darwin `<dlfcn.h>`: `RTLD_LAZY/NOW/LOCAL/GLOBAL/NOLOAD/NODELETE/
  DEFAULT/SELF/NEXT` values, `dl_info` layout, `dlerror` lifetime
  semantics; dyld: flat vs two-level namespace, `dynamic_lookup`
  addons, initializer order.
- This repo: `agents-node/17-npm-cli.md` (bottle layout, M-ladder,
  §5 spawn/exec gating for the `npm install` supply line),
  `agents-node/02-dep-initializers.md` (DFS post-order, capture-after-
  binds), `agents-node/03-libuv-init.md` (identity forwarding),
  `agents-node/11-tls.md` (`scan_tlv_image`/per-image TLV),
  `agents-next/42-worker-threads.md` §8.3 (worker `dlopen` pointer),
  `src/tl.c` (`host_call_dispatch`, `resolve_symbol`,
  `dep_phase1/2`, `LoaderSnap`, `register_exports_current`,
  `find_guest_lib`, `drain_atexit_filtered`).
