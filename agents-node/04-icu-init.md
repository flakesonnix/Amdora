# Agent 04 (node) — icu4c@79 static initialization under tl

Status: spec for running the arm64 Homebrew Node bottle under `tl`
(`TranslationLayer/src/tl.c`, x86_64 host interpreting arm64 guest images
in-process). Verified 2026-12-26 by inspecting the extracted bottle at
`/tmp/brew-arm` on the Intel host (`otool -L/-D/-l`, `nm`, `ar t`, `strings`;
the arm64 tools themselves cannot execute on this host — `icuinfo` reports
"bad CPU type in executable").

---

## 1. What the bottle actually contains (no `.dat` file)

ICU 79.1 is shipped **data-linked**, not as an external data file. There is
no `icudt79l.dat` anywhere under `/tmp/brew-arm` (`find -name "*.dat"` and
`-name "icudt*"` are empty for both formulae):

| Host path (`/tmp/brew-arm`) | Size | Role |
|---|---|---|
| `icu4c@79/79.1/lib/libicudata.79.1.dylib` | 33,833,472 B | pure data image; one export `_icudt79_dat` |
| `icu4c@79/79.1/lib/libicudata.a` | 33,558,928 B | static variant, single member (below) |
| `icu4c@79/79.1/lib/libicuuc.79.1.dylib` | 1,902,192 B | common code (`udata`, converters, …) |
| `icu4c@79/79.1/lib/libicui18n.79.1.dylib` | 3,195,456 B | i18n code (collation, formatting, …) |
| `icu4c@79/79.1/lib/libicuuc.a` / `libicui18n.a` | 2.9 MB / 5.6 MB | static code archives |
| `icu4c@79/79.1/lib/icu/79.1/{Makefile.inc,pkgdata.inc}` | text | build-time config (see §5) |
| `icu4c@79/79.1/share/icu/79.1/` | `LICENSE`, `config/mh-darwin` only | no runtime data |

`libicudata.79.1.dylib` layout (`otool -l`, `nm -gU`):

```
__TEXT vmaddr 0x0  vmsize 0x2004000
  __text   addr 0xb50 size 0x0
  __const  addr 0xb50 size 0x2000e90   <- the whole common-data blob
__DATA   (empty)   __LINKEDIT
_icudt79_dat  at 0xb50 (16-byte aligned)
```

`libicudata.a` is a one-object archive: `ar t` → `icudt79l_dat.o`, exporting
the same `_icudt79_dat` in `__TEXT,__const`. **The dylib and the `.a` carry
byte-identical payload** (blob size `0x2000e90` in both); choosing static vs
dynamic only changes *how the symbol reaches `libicuuc`* (§3), never the data.

Node side (`/tmp/brew-arm/node/26.15.1_2/`):

```
bin/node                    33,640 B arm64 stub; LC_RPATH @loader_path/../lib;
                              calls node::Start; loads @rpath/libnode.147.dylib
lib/libnode.147.dylib       58 MB, NODE_MODULE_VERSION 147 (Node 26.15.1)
  otool -L … @@HOMEBREW_PREFIX@@/opt/icu4c@79/lib/libicui18n.79.dylib
             @@HOMEBREW_PREFIX@@/opt/icu4c@79/lib/libicuuc.79.dylib
             (no direct libicudata dependency — it is transitive)
```

`libicuuc`/`libicui18n` in turn load `@loader_path/libicudata.79.dylib`
(`otool -L`), i.e. `@loader_path` = the directory containing `libicuuc`,
which in the extracted layout is `…/icu4c@79/79.1/lib/`. Versioned names are
symlinks: `libicu*.79.dylib -> libicu*.79.1.dylib -> (.dylib)`.

### Names that matter (there is no `__ICU_DATA_NAME` in the bottle)

The prompt's `__ICU_DATA_NAME` does not exist as a macro or symbol in
icu4c@79. The two real spellings (`include/unicode/utypes.h:154,171,184-189`
in the bottle) are:

| Macro | Expansion for 79.1/arm64 | Used for |
|---|---|---|
| `U_ICUDATA_NAME` | `"icudt" "79" "l"` = **`icudt79l`** (`l` = little-endian ASCII, `U_ICUDATA_TYPE_LETTER`) | file-system lookup: `<dir>/icudt79l.dat`, sub-packages `icudt79l-<type>-…` |
| `U_ICUDATA_ENTRY_POINT` | **`icudt79_dat`** (`U_DEF_ICUDATA_ENTRY_POINT(79,"")`, empty lib suffix on Darwin) | the linked-in symbol in `libicudata` |

Node's own error string (in `libnode.147.dylib` `strings`) ties them
together: *"…contains `icudt79l.dat`…"* for the `--icu-data-dir` /
`NODE_ICU_DATA` override path, and `--icu-data-dir` help text appends
*"(note: linked-in ICU data is present)"* — this build defaults to the
linked-in blob and only touches a `.dat` file if explicitly told to (§5).

## 2. Initialization sequence under tl

`tl` never `dlopen`s the guest ICU libraries on the host; it loads them as
further guest images (`load_guest_deps` → `dep_phase1`/`dep_phase2`,
`tl.c:2164ff`), registers their exports, and binds inter-image references
(chained fixups / classic dyld binds) to **guest VAs** (`slide + preferred`).
So "static initialization" here means: the data blob is already resident in
guest `__TEXT` before any guest code runs; ICU init is reduced to
validating and registering a pointer to it.

1. **Image load.** `bin/node` → `libnode.147.dylib` → `libicui18n.79`,
   `libicuuc.79` → (via `@loader_path`) `libicudata.79`. `libicuuc`'s
   reference to `_icudt79_dat` (undefined `U` in `libicuuc.a(udata.ao)`,
   confirmed by `nm`) binds to `libicudata`'s export:
   `preferred 0xb50 + slide`. No file I/O, no `mmap` of data yet.
   *Static-archive variant:* if a guest binary were pre-linked against
   `libicuuc.a + libicudata.a`, the linker would pull `icudt79l_dat.o`
   (only because `udata.ao` references `_icudt79_dat`) into that image's
   own `__TEXT,__const`; steps 2–4 are identical, minus the dep load.
2. **Node process init (main guest thread).** `node::Start` →
   `InitializeOncePerProcess` → ICU init (`u_init` family). This happens
   once, before worker threads exist — see §6.
3. **First data open.** The first `udata_open`/`udata_openChoice`
   (converter, collator, `ures_open`, …) misses the RAM cache
   (`udata_findCachedData`) and calls the internal
   `openCommonData`/`setCommonICUData` path (`udata.ao`, `nm`-verified):
   it takes `&_icudt79_dat`, validates the common-data header
   (`udata_checkCommonData_79`: magic + `DataVersion`/`79.1`,
   `libicudataver`), appends it to `gCommonICUDataArray`, and sets
   `gHaveTriedToLoadCommonData`. The header lives at blob offset 0, so
   this is a read of guest `__TEXT,__const` — no host call involved.
4. **Steady state.** Every later open searches the registered package(s)
   by their table of contents *inside the blob*; `udata_getMemory`
   returns `blob + offset` (zero-copy pointer into guest memory).
   `udata_close` on such an item is a no-op for the mapping (items backed
   by `libicudata` are never `munmap`ped). A cleanup is registered with
   `ucln_common_registerCleanup_79` (`udata_cleanup`).

Only if the linked-in data is absent/invalid **or** file access is
explicitly enabled-with-a-directory does ICU go to the filesystem (§4).

## 3. `udata_findDataFile` / search order (reconstructed from `udata.ao`)

ICU 79 has no exported symbol literally named `udata_findDataFile`; the
mechanism lives in `common/udata.cpp` as `UDataPathIterator` +
`openCommonData` + `doLoadFromCommonData`/`doLoadFromIndividualFiles`
(all present as locals in the bottle's `udata.ao`). Search order for
system data (`udata_openChoice`), with confirmed backing symbols:

1. **Cache** — `gCommonDataCache` (hash, guarded by `_umtx_lock_79`);
   helper `udata_findCachedData`, `udata_cacheDataItem`.
2. **Explicitly set packages** — `gCommonICUDataArray`, in
   `udata_setCommonData_79` call order. The linked-in package is inserted
   lazily at this stage on first miss (step 3 above), which is why
   `udata.h` warns that setting common data *after* first use puts the
   default package first. Application packages
   (`udata_setAppData_79`, `ICUDATA` alias strings in `udata.ao`) are a
   separate, unaffected list.
3. **Filesystem** (policy in `gDataFileAccess`, default
   `UDATA_FILES_FIRST`): `UDataPathIterator` walks the data directory
   (`u_getDataDirectory_79`, §5) yielding, per directory,
   `<dir>/icudt79l.dat` first (package mode, `doLoadFromCommonData`),
   then individual files `<dir>/<type>/<name>.<type>`
   (`doLoadFromIndividualFiles`) — reversed under
   `UDATA_PACKAGES_FIRST`. `UDATA_ONLY_PACKAGES` skips individual files;
   `UDATA_NO_FILES` skips the filesystem entirely and forces
   linked-in/`setCommonData` data only. `udata_setFileAccess_79` sets the
   policy and, per `udata.h`, *must* precede any load and is **not
   thread-safe**.

For the Node bottle as-is, step 3 is unreachable in normal operation:
step 2's linked-in package always hits. Note `strings libicuuc` also
contains `icudt79l-brkitr`, `-curr`, `-lang`, `-region` — ICU4X-linked
sub-package names used by *other* consumers, not file expectations of
this bottle.

## 4. The `.dat` fallback: `fopen`/`mmap` through tl's host marshaling

When a `.dat` *is* loaded (override dir, custom ICU build, test guests),
`udata.ao` calls `_uprv_mapFile_79` from `umapfile.ao` (disassembly
verified). Per Darwin `umapfile.c` semantics visible in the object:

```
_uprv_mapFile_79(map, path, &err):
  open(path, O_RDONLY)          # U _open
  if fd < 0 -> fail
  stat(path, &st); len = st.st_size   # st_size read at [sp,#0x60]
  if len <= 0 -> close, fail
  base = mmap(NULL, len, PROT_READ(1), MAP_SHARED(1), fd, 0)   # U _mmap
  close(fd)
  map->{base@+0x20 … }  # stores ptr, end=ptr+len@+0x8/+0x20, len@+0x30
_uprv_unmapFile_79(map):  munmap(base, len)   # U _munmap
```

`fopen` is not on this path (a `_fopen$DARWIN_EXTSN` reference exists
elsewhere in `libicuuc.a`, for stdio-based ICU IO such as `libicuio` /
plugins); the common-data path is `open`+`stat`+`mmap` only. Individual-
file loading (`doLoadFromIndividualFiles`) uses the same mapper.

**tl implications** (`tl.c` `host_call_dispatch`): `open`/`stat`/`mmap`/
`fopen` are generic SysV host calls — no marshalling table entry except:

- `mmap` is special-cased to `add_region(ret, ret+len)`, which is exactly
  what `udata_getMemory` needs: the returned host pointer is also a valid
  guest pointer (guest segments are host-mapped in the same process), and
  the interpreter's `in_regions` checks pass on later reads.
- Path strings and `FILE*` need no translation for the same reason:
  guest `char*` into host `open/fopen` is valid as-is.
- **Hazard — `stat` layout:** `_uprv_mapFile` reads `st_size` at the
  *arm64* `struct stat` offset, but tl passes the buffer straight to the
  host (x86_64) `stat` with no translation (contrast `readdir`, which tl
  *does* translate, `tl.c` `host_call_dispatch`). If the x86_64/arm64
  `stat` offsets differ, the size is garbage and the map fails or is
  truncated. This is one more reason to prefer the linked-in path (§2):
  it never touches `stat`. Verify under `TL_TRACE_IMPORTS=1` before
  relying on any `--icu-data-dir` fallback.
- **Hazard — `munmap` lifetime:** a guest `munmap` of an ICU-mapped
  region goes to the host; tl's region table is not pruned by it (only
  `add_region` on `mmap`). Harmless for read-only data that lives for the
  process lifetime, but do not `udata_close` a file-backed package and
  then re-open expecting a fresh map at the same address.

## 5. What Node expects at runtime, and the `/tmp/brew-arm` mapping

### Files (guest install names → host paths)

tl resolves guest deps in `find_guest_lib` (`tl.c:2138ff`): literal path,
then `@@HOMEBREW_PREFIX@@`/`@@HOMEBREW_CELLAR@@` substitution against
`root = <exec_dir>/../../..`, then `@rpath`/`@loader_path`/
`@executable_path`, then a basename recursive search under `root`
(depth 6). For `/tmp/brew-arm/node/26.15.1_2/bin`, `root` is
`/tmp/brew-arm`, so `@@HOMEBREW_PREFIX@@/opt/icu4c@79/lib/…` expands to
`/tmp/brew-arm/opt/icu4c@79/lib/…` — which does **not** exist in this
extracted layout (`/tmp/brew-arm/<formula>/<version>/…`). Resolution
therefore falls through to the basename search, which finds the files
below. (If you re-extract with an `opt/` symlink farm —
`<root>/opt/icu4c@79 -> ../icu4c@79/79.1` — the first substitution hits
directly and the search is only a fallback.)

| # | Guest `LC_LOAD_DYLIB` string | Resolves host-side to | Needed at |
|---|---|---|---|
| 1 | `@@HOMEBREW_PREFIX@@/opt/node/lib/libnode.147.dylib` (`bin/node`) | `node/26.15.1_2/lib/libnode.147.dylib` (58 MB) | startup |
| 2 | `@@HOMEBREW_PREFIX@@/opt/icu4c@79/lib/libicui18n.79.dylib` (`libnode`) | `icu4c@79/79.1/lib/libicui18n.79.1.dylib` | `Intl`/i18n code, loaded with libnode |
| 3 | `@@HOMEBREW_PREFIX@@/opt/icu4c@79/lib/libicuuc.79.dylib` (`libnode`, `libicui18n`) | `icu4c@79/79.1/lib/libicuuc.79.1.dylib` | with libnode |
| 4 | `@loader_path/libicudata.79.dylib` (`libicuuc`, `libicui18n`) | `icu4c@79/79.1/lib/libicudata.79.1.dylib` — **the data** | bound at load; read on first ICU open |

Plus libnode's other `@@HOMEBREW_PREFIX@@/opt/<dep>/lib/…` deps (libuv,
openssl@4, ada-url, … — outside this agent's scope, same resolution rule).

**No data file is required.** In particular Node needs *no*
`icudt79l.dat`, and `share/icu/79.1/` + `lib/icu/79.1/` are build-time
text only. `pkgdata.inc` confirms the configuration:
`ICUDATA_NAME = icudt79l`, `ICUPKGDATA_DIR`/`ICUDATA_DIR` commented out
(no compile-time `ICU_DATA_DIR`), `Libs.private: -licudata` in
`icu-uc.pc`.

### Environment / flags that would change this (do not set them by default)

| Knob | Consumer | Effect under tl |
|---|---|---|
| `NODE_ICU_DATA=<dir>` or `--icu-data-dir=<dir>` | Node/libnode | Node reads `<dir>/icudt79l.dat` and calls `udata_setCommonData`. Only correct knob if you *want* file-backed data; subject to the §4 `stat` hazard. Unset ⇒ linked-in blob (help text: "linked-in ICU data is present"). |
| `ICU_DATA=<dir>` | ICU `u_getDataDirectory` (`putil.ao` confirms `getenv("ICU_DATA")`) | Sets the §3 step-3 search directory for *custom/individual* data. Harmless if unset (linked-in hits first); precedence: `u_setDataDirectory()` > `ICU_DATA` > compile-time `ICU_DATA_DIR` (absent here) > `""`. |
| `ICU_TIMEZONE_FILES_DIR` | ICU tz loading | `putil.ao` string; only consulted for tz file overrides (`zoneinfo64` is inside the blob). Leave unset. |

If an external `.dat` is ever supplied it must be the **79.1
little-endian** package (`icudt79l.dat`, ~32 MiB, matching
`U_ICU_DATA_VERSION "79.1"` / `DataVersion` in `icudataver.h`) — extract
it from `libicudata.79.1.dylib`'s `__TEXT,__const` (offset `0xb50`,
length `0x2000e90`) or rebuild with `pkgdata -m common`; a mismatched
major version fails `udata_checkCommonData` and ICU aborts init
(`ERR_NO_ICU` path in Node).

## 6. Thread safety

Facts from the bottle (`udata.ao` symbols) and headers:

- **Lazy common-data load is init-once.** `gCommonDataCacheInitOnce` is a
  `UInitOnce` (`umtx_initImplPreInit`/`PostInit`); `gHaveTriedToLoadCommonData`
  makes the linked-in registration happen at most once; the cache hash is
  mutated under `_umtx_lock_79`. Concurrent first-opens from several
  threads are therefore safe *for reads/opens*.
- **Configuration is not.** `udata_setFileAccess` ("must be called before
  any ICU data is loaded … not multithread safe", `udata.h`),
  `u_setDataDirectory` ("at most once … not thread-safe", `putil.h`), and
  `udata_setCommonData`/`udata_setAppData` (order-sensitive, no-op with
  `U_USING_DEFAULT_WARNING` after the fact) must all run single-threaded
  before first use. `udata_cleanup` (exit) likewise assumes quiescence.

Under tl this maps cleanly: the interpreter `Cpu` is `_Thread_local`
(`tl.c:165`) and guest `pthread_create` spawns a real host thread running
the same interpreter (`guest_thread_entry`), so guest `__DATA` (the
`gCommon*` globals) is genuinely shared host memory and ICU's `umtx`
mutexes bottom out in host `pthread_mutex_lock` calls marshaled through
tl. Implications:

1. Keep Node's single-threaded startup init (§2 step 2) — it satisfies
   ICU's contract for free; worker threads only *open* data afterwards.
2. Never call the §5 env/flag setters lazily or from a worker: if
   `--icu-data-dir` is used, Node must (and does) apply it during
   process init, before any `udata_open`.
3. The init-once spin is guest code interpreted at tl speed; a contending
   thread burns interpreter steps but cannot deadlock on tl state —
   except the §4 `stat` hazard, which can make the *losing* thread retry
   the filesystem path forever. Another reason the linked-in path is the
   supported configuration.
4. `ICU_DATA`/`NODE_ICU_DATA` must be in the guest `envp` tl builds from
   the host environment (`tl.c` `run_mode` copies `environ` verbatim);
   setting them host-side after launch has no effect on a running guest.

## 7. tl implementation checklist (for the integrator)

1. Ensure `load_guest_deps` finds rows 2–4 of §5 from
   `/tmp/brew-arm/node/26.15.1_2/bin/node` (basename-search fallback, or
   provide `<root>/opt/…` symlinks). Verify with `TL_DEBUG_INITS=1`:
   `dep install=…libicudata.79.dylib cand=…/libicudata.79.1.dylib`.
2. Confirm the `_icudt79_dat` bind lands in `libicudata`'s
   `__TEXT,__const` (`slide+0xb50`), **not** a host `dlsym` stub —
   `resolve_symbol` must prefer guest exports (it does for image-local
   binds; assert no "unresolved import _icudt79_dat" in
   `TL_TRACE_IMPORTS=1`).
3. Run Node with `NODE_ICU_DATA`, `--icu-data-dir`, and `ICU_DATA` unset;
   expect zero `open`/`mmap` host calls for ICU data and
   `process.versions.icu == "79.1"` / working `Intl` from guest code.
4. Only if file-backed data is ever needed: run with
   `TL_TRACE_IMPORTS=1`, confirm `_uprv_mapFile`'s `stat().st_size`
   reads correctly across the arch boundary (§4 hazard); fix by
   translating `stat`/`fstat` buffers in tl (as already done for
   `readdir`) if it does not.
5. Sanity guest: `tl-run /tmp/brew-arm/icu4c@79/79.1/bin/icuinfo` should
   print the data version from the linked-in blob with no `.dat` present
   (it cannot run natively on this Intel host).
