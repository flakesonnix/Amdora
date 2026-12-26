# 28 — ICU data validation: `_icudt79_dat` bind + `udata_open` linked-in path under tl's multi-image loader

| | |
|---|---|
| Agent | 28/50 — ICU data validation (`agents-next`) |
| Owns | Verification that (a) `libicuuc`'s reference to `_icudt79_dat` binds, via tl's guest-export table, to the `libicudata` image's `__TEXT,__const` blob — never to a host `dlsym` result or the shared stub — and (b) the first `udata_open` then runs entirely on that linked-in blob with no guest file I/O. No loader code in this doc. |
| Inputs | `agents-node/04-icu-init.md` (the ICU init spec this validates: §1 bottle layout, §2 init sequence, §3 search order, §4 `.dat` fallback hazards, §5 path/env mapping, §7 checklist items 2–3, 5); loader in `src/tl.c` (`load_guest_deps`, `dep_phase1`/`dep_phase2`, `register_exports_current`/`trie_walk`, `apply_image_binds`/`apply_chained`/`apply_bind_stream`, `resolve_symbol`/`guest_sym_lookup`); live runs §5 below |
| Output | A two-claim verdict with live evidence (§5), the exact mechanism being asserted (§3–§4), a pass/fail procedure to close the still-blocked end-to-end claim (§6), a failure-mode table (§7), and a sign-off checklist (§9) |

**Decision in one paragraph:** the bind half is **proven live, 3/3 runs**:
tl's two-phase loader registers `libicudata`'s single export before any
binds run, and `libicuuc`'s `_icudt79_dat` resolves to
`libicudata_image_actual + 0xb50` (guest) with zero unresolved imports —
exactly the `slide + preferred` result 04 §2 step 1 predicts. The
`udata_open`-on-linked-data half is **not yet proven end-to-end**: the
`icuinfo` fixture dies (exit 139, no stdout) at the first host-dispatched
`std::__call_once` after all binds succeed, before ICU prints anything
read from the blob (§5.3). That crash is consistent with the generic host
call path invoking a *guest* callback on the host — `pthread_once` has a
guest-handler intercept, `__call_once` does not — but that mechanism is a
hypothesis with named discriminators, not an established cause, and it
must not be papered over by claiming `icuinfo`/`Intl` pass. §6 gives the
rerun procedure that closes the second claim once that intercept exists;
until then the honest status is **bind PASS, linked-in open BLOCKED
DOWNSTREAM**.

---

## 1. The two claims under test

| # | Claim | Source | Verdict (§5) |
|---|---|---|---|
| A | `_icudt79_dat` binds guest-first: GOT slot in `libicuuc` := `libicudata` actual base + `0xb50`, addend 0. No host `dlsym`, no `host_stub`. | 04 §2 step 1, §7 item 2 | **PASS** (live, 3/3) |
| B | First `udata_open` validates/registers the linked-in common-data header and serves data zero-copy from guest `__TEXT,__const`. | 04 §2 steps 3–4 | **BLOCKED** downstream of binds (§5.3); procedure in §6 |
| C | No guest file I/O for ICU data: no `open`/`stat`/`mmap` of `icudt79l.dat` or individual files, with the knob env vars unset. | 04 §3 step 3 unreachable, §5 env table, §7 item 3 | ** implied by B, not yet independently proven** — proof method in §6.2 |

Claims B and C are the same event viewed two ways: if the linked-in
package hits in `gCommonICUDataArray` (04 §3 step 2), the filesystem
step 3 is never reached. There is no separate "file path that also
works" to validate here; the `.dat` fallback (04 §4, including its
cross-arch `stat` hazard) is explicitly out of scope (§8).

## 2. Fixture and static pre-checks

Pinned fixture: the extracted arm64 Homebrew bottle under
`/tmp/brew-arm`, layouts per 04 §1/§5. Everything below was re-checked
live on 2026-12-26:

```sh
$ otool -l /tmp/brew-arm/icu4c@79/79.1/lib/libicudata.79.1.dylib
  __TEXT vmaddr 0x0 vmsize 0x2004000
    __text  addr 0xb50 size 0x0
    __const addr 0xb50 size 0x2000e90        <- the whole common-data blob
$ nm -gU /tmp/brew-arm/icu4c@79/79.1/lib/libicudata.79.1.dylib
  0000000000000b50 S _icudt79_dat            <- the image's ONLY export
$ nm /tmp/brew-arm/icu4c@79/79.1/lib/libicuuc.a | grep -w _icudt79_dat
                       U _icudt79_dat      <- referencer is libicuuc (udata)
$ otool -L /tmp/brew-arm/icu4c@79/79.1/lib/libicuuc.79.1.dylib
  @loader_path/libicudata.79.dylib          <- how libicuuc reaches the blob
$ find /tmp/brew-arm -name '*.dat'          <- (empty: no data file exists to find)
$ xxd -l 96 -s 2896 /tmp/brew-arm/icu4c@79/79.1/lib/libicudata.79.1.dylib
  00000b50: 9000 da27 1400 0000 0000 0200 436d 6e44  ...'........CmnD
  00000b60: 0100 0000 0300 0000 2043 6f70 7972 6967  ........ Copyrig
```

The header word at blob+0 (`da27…`, `"CmnD"` at +0xe, copyright string
at +0x20) is what guest `udata_checkCommonData_79` validates (04 §2
step 3) — note this validation executes as *interpreted guest code
reading guest memory*; tl has no special case for it and needs none.

Runtime preconditions (04 §5, §7 item 3): `NODE_ICU_DATA`,
`--icu-data-dir` (Node only), and `ICU_DATA` all **unset**, so nothing
steers ICU to the filesystem before the linked-in package is tried.
The fixture guest is `icu4c@79/79.1/bin/icuinfo` — small, and its whole
job is printing data-version/locale info read through `udata_open`
(04 §7 item 5) — with Node (`process.versions.icu`, `Intl`) as the
second-level check in §6.3.

## 3. Claim A mechanism: how the bind must land under the multi-image loader

### 3.1 Load order makes the export exist before it is referenced

`load_guest_deps` (`src/tl.c`) walks a BFS queue of `LC_LOAD_DYLIB`
install names, dedups on install string and on resolved `realpath`,
and runs in two strict phases — this ordering is the whole ballgame:

1. **Phase 1** (`dep_phase1`, per dep): `load_file` + `map_guest`
   (one `mmap` span per image, segments `mmap`ed at
   `preferred + slide`, `add_region`ed per segment), then
   `register_exports_current()`, then save a `LoaderSnap` and restore
   the main image's loader globals. No binds yet.
2. **Phase 2** (`dep_phase2`, per dep, only after *every* dep's
   phase 1): `snap_restore`, `apply_image_binds`, post-bind
   `__mod_init_func` capture, `snap_restore` back.

Observed BFS order for the `icuinfo` closure is
`libicutu → libicui18n → libicuuc → libicudata` — i.e. the data image
loads *last*, after its referencer. Under a single-image or
bind-as-you-load loader, `libicuuc`'s binds would run before
`_icudt79_dat` existed anywhere. It works here only because phase 2
starts after the last phase 1. **Any refactor that interleaves drain-
and-bind breaks claim A silently** (symptom in §7, row 1); the
validation in §6 greps the phase ordering, not just the final address.

`find_guest_lib` resolution for the two install names that reach
`libicudata` (04 §5 table, row 4):

| Install name | From | Resolves via |
|---|---|---|
| `@@HOMEBREW_CELLAR@@/icu4c@79/79.1/lib/libicudata.79.dylib` | `icuinfo` (main) | `@@HOMEBREW_CELLAR@@` → `root` substitution (`root = <exec_dir>/../../..`) |
| `@loader_path/libicudata.79.dylib` | `libicuuc`, `libicui18n` | `@loader_path` = referring image's dir |

Both land on the same `realpath`, so dedup loads the image **once**
(live log §5 shows one `load_dep_image …libicudata.79.1.dylib`).

### 3.2 Export registration: exactly one symbol, at `actual + 0xb50`

`register_exports_current()` walks the image's exports trie
(`LC_DYLD_EXPORTS_TRIE` / `LC_DYLD_INFO` export fields captured by
`load_file`) via `trie_walk`, and for each terminal node calls
`guest_sym_add(name, image_actual + addr)`. It then registers the
underscore-variant spelling of every name lacking one, so both
`icudt79_dat` and `_icudt79_dat` point at the same guest address.
For `libicudata` this is one entry: prefix `"_icudt79_dat"` (trie
keys carry the Mach-O underscore), `addr = 0xb50` (preferred VA from
`nm`, §2), value `g_image_actual + 0xb50` — `g_image_actual` is this
image's own `mmap` base, captured while the image is current, before
`LoaderSnap` restore swaps the globals back.

### 3.3 Binding: `resolve_symbol` is guest-first, and the cache cannot poison it here

`apply_image_binds` (segments temporarily `PROT_READ|PROT_WRITE`,
restored to `initprot` after) tries, in order: chained fixups
(`apply_chained`: formats 1/2/3 import tables pre-resolved through
`resolve_symbol(name) + import_addend`, then per-bind addend),
classic rebase/bind streams (`apply_bind_stream`, sleb addend),
weak/lazy streams, and only if nothing applied, the indirect-symbol
fallback (`apply_indirect_fallback`). Every path funnels the symbol
name into `resolve_symbol`, whose order is:

1. **`g_imports` cache scan** (by stripped name) — a previous
   resolution of the same name wins outright.
2. **Guest exports** (`guest_sym_lookup`, bare name then
   `_`-prefixed) → returns the guest VA, caches it, done.
3. **Host `dlsym`** (libSystem, `RTLD_DEFAULT`, tl's own `dlopen`ed
   guest-lib handles, with the `stat$INODE64`-style remap table).
4. **`dyld_stub_binder` / shared `host_stub`** (returns 0) — logged
   as `unresolved import … -> stub returning 0` under
   `TL_TRACE_IMPORTS=1`.

For `_icudt79_dat`: step 3 can never succeed (no host library exports
that symbol), so guest-first ordering at step 2 is load-bearing — if
guest lookup ever ran *after* host `dlsym`, claim A would bind the
stub and ICU data opens would read address 0. The step-1 cache is the
subtle hazard: it is checked *before* guest exports, so a name
resolved (and cached as stub) before its exporting image registers
would stay poisoned. The two-phase loader (§3.1) is precisely what
prevents this: no `resolve_symbol` call for any dep import happens
until all phase-1 registrations are complete. §6 asserts this
ordering from the log (`exports registered: 1` precedes the
`import _icudt79_dat -> guest` line) rather than assuming it.

Expected addend is **0** (the referencer wants the blob base, not an
offset into it), under every format: chained import addend 0 +
bind addend 0. A nonzero result here is a bind-arithmetic bug
(`agents-node/20` H1), distinguishable because the error is exactly
the addend, not a slide-sized error (§7, row 3).

### 3.4 Data-symbol semantics: the slot is dereferenced, never called

`resolve_symbol` returns the guest VA dressed as a `void*`
function pointer, like every other resolution. For this symbol that
is fine and must stay fine: the GOT/data slot is *loaded from* by
`udata` guest code and the resulting pointer dereferenced by
interpreted loads/stores — PC never becomes `…b50`. Two loader
properties make those dereferences work: the blob segment is
`add_region`ed at `map_guest` (`__TEXT` initprot r-x/r-- is restored
after binds, reads still fine), and guest memory is identity-mapped
in the host process, so no VA translation intervenes (04 §4). If a
future "data symbols must not bind through the function table" cleanup
special-cases this name, claim A breaks; conversely, if the slot ever
*is* branched through, `import_name_for_pc`'s `in_regions`
short-circuit means the interpreter fetches bytes at `0xb50` as
instructions — garbage-opcode 126, not a silent host call (§7, row 4).

## 4. Claim B mechanism: the linked-in `udata_open` path (per 04 §2–§3)

With the bind landed, steady-state behaviour needs nothing from tl:

1. Node/`icuinfo` process init runs single-threaded; ICU init
   (`u_init` family) proceeds (04 §2 step 2, §6 thread contract).
2. First data open misses `gCommonDataCache`
   (`udata_findCachedData`), enters `openCommonData`/
   `setCommonICUData`: takes `&_icudt79_dat` (the bound slot), runs
   `udata_checkCommonData_79` over the header at blob+0 (§2 hexdump) —
   magic + `DataVersion` 79.1 — appends the package to
   `gCommonICUDataArray`, sets `gHaveTriedToLoadCommonData`. Pure
   guest reads of guest `__TEXT,__const`; no host call marshaled.
3. Every later open searches the registered package's in-blob table
   of contents; `udata_getMemory` returns `blob + offset` (zero-copy);
   `udata_close` on such an item never `munmap`s (04 §2 step 4).

The filesystem tier (04 §3 step 3: `UDataPathIterator` →
`icudt79l.dat` / individual files via `_uprv_mapFile`'s
`open`+`stat`+`mmap`, 04 §4) is reachable only if step 2 fails or a
knob (§2 preconditions) forces it. Validation must therefore show
step 2 *succeeding*, not merely that no file open was logged — a run
that fails to open anything at all also logs no file opens.

## 5. Live evidence (2026-12-26, Intel host, `/tmp/brew-arm` bottle)

Command (no `timeout(1)` on this host; `perl -e 'alarm …'` watchdog
per `agents-node/20` §3):

```sh
cd TranslationLayer
perl -e 'alarm 110; exec @ARGV' env -u NODE_ICU_DATA -u ICU_DATA \
  TL_DEBUG_INITS=1 TL_TRACE_IMPORTS=1 TL_MAX_STEPS=200000000 \
  ./tl-run /tmp/brew-arm/icu4c@79/79.1/bin/icuinfo
```

### 5.1 Claim A: PASS, 3/3 identical

| Run | `libicudata` mapped (`actual`) | Bind line | `actual + 0xb50` | Unresolved imports in log |
|---|---|---|---|---|
| 1 | `0x104a94000` | `import _icudt79_dat -> guest 0x104a94b50` | `0x104a94b50` ✓ | 0 |
| 2 | (ASLR slide differs) | `import _icudt79_dat -> guest 0x10b82fb50` | suffix `…b50` ✓ | 0 |
| 3 | (ASLR slide differs) | `import _icudt79_dat -> guest 0x110ab8b50` | suffix `…b50` ✓ | 0 |

Corroborating lines, every run: `DEBUG dep install=…libicudata.79.dylib
cand=…/libicudata.79.1.dylib` (both install-name spellings, §3.1),
`DEBUG exports registered: 1 total guest syms=9411` at `libicudata`
load (§3.2 — exactly one export, as `nm` predicts), `DEBUG dep binds
ok=1` for `libicuuc` and `libicudata`, and **no**
`import _icudt79_dat -> host …` or `-> stub returning 0` line
(counts 0/0/1 for host/stub/guest across the log). The bind line
appears after the exports-registration line, confirming the §3.3
no-cache-poisoning ordering.

### 5.2 What this does not yet show

No stdout was produced in any run, and the log tail is identical
3/3:

```
DEBUG slide=… actual=… prefbase=0x100000000 ninits=0
tl-run: call _ZNSt3__111__call_onceERVmPvPFvS2_E(0x…,0x…,0x…,0x…) -> ret 0x…
(exit 139)
```

Exit 139 with no `guest memory fault` diagnostic: the process dies
immediately after dispatching the host libc++
`std::__call_once(unsigned long&, void*, void(*)(void*), void*)`
call, whose third argument is a guest function pointer. `tl.c` has a
`pthread_once` intercept that runs the handler as guest code
(`run_guest_handler`/`run_guest_fn2`), but **no `__call_once`
intercept** — a grep finds no such case in `host_call_dispatch`, so
this call takes the generic host path, handing arm64 code bytes to
x86 host execution. That is the leading hypothesis for the 139;
alternatives (host mutex state corrupted by an earlier marshaled
call, guestinit-routine state) are not excluded by the log alone.

### 5.3 Consequences for claims B and C

ICU 79's init-once machinery (`umtx_initImpl`, 04 §6) is implemented
with `std::call_once`, and `_u_init_79` binds guest-side just before
the crash — so the `call_once` is plausibly on the `u_init` path,
*before* the first `udata_open` completes. But "plausibly" is not
evidence: the log contains no `udata_openChoice` call line, no
`call … -> ret` line for any data open, and no printed data version.
Therefore:

- Claim B (header validated, data served from blob) is **unproven** —
  the blob was demonstrably *addressable* (correct bind, readable
  `__TEXT`), but no guest code is yet observed reading it through ICU.
- Claim C (no file I/O) is **vacuously true so far** and proves
  nothing (§4 caveat). Note the log *does* show `_stat`/`_mmap`
  imports resolving host-side during `libicuuc` binds — import
  resolution at load is not a call; §6.2 handles this properly.

Do not let §5.1's clean PASS be quoted as "`icuinfo` works". It does
not, yet.

## 6. Procedure to close claims B and C

### 6.1 `icuinfo` acceptance rerun (when the `__call_once` intercept lands)

The fix this depends on — intercept `_ZNSt3__111__call_once…` in
`host_call_dispatch` alongside `pthread_once`, running the guest
init routine via `run_guest_fn2` and maintaining the same
already-done shadow state — belongs to the callback-bridging work
(`agents-node/20` M2.4), not to this validation. Once it exists:

```sh
perl -e 'alarm 300; exec @ARGV' env -u NODE_ICU_DATA -u ICU_DATA \
  TL_DEBUG_INITS=1 TL_TRACE_IMPORTS=1 TL_MAX_STEPS=2000000000 \
  ./tl-run /tmp/brew-arm/icu4c@79/79.1/bin/icuinfo >out.txt 2>err.log
echo "exit=$?";  cat out.txt
grep -c 'import _icudt79_dat -> guest'  err.log   # == 1
grep -c 'import _icudt79_dat -> host'   err.log   # == 0
grep -c 'import _icudt79_dat -> stub'   err.log   # == 0
grep -c 'unresolved import.*_icudt79_dat' err.log # == 0
```

**Pass criteria, all required, ×3 consecutive runs:** exit 0;
stdout is the `icuinfo` report carrying the linked-in data version
(`79.1`, cf. 04 §5/§7) with no `.dat` anywhere under `/tmp/brew-arm`
(§2 `find` stays empty — this is the cheap strong proof of C: success
with nothing to open); the four greps above; `DEBUG dep binds ok=1`
present for both `libicuuc` and `libicudata` (guards §7 row 6).
Step budget is a ceiling, not a target (`agents-node/20` §4.3):
record steps-to-exit by bisection and wall time; a hang inside
`__call_once` with zero step progress is a callback-marshaling bug,
not a budget problem.

### 6.2 Proving "no guest file I/O" (claim C) rigorously

Three layers, in decreasing strength — do at least the first two:

1. **Existence proof (sufficient with §6.1):** the run succeeds with
   `find /tmp/brew-arm -name '*.dat'` empty and `ICU_DATA`/
   `NODE_ICU_DATA` unset. ICU cannot have read a package file that
   does not exist; the only data source left is the blob. (Loader-
   side host `fopen` of the `.dylib` *images themselves* by tl at
   load time is expected and is not guest ICU file I/O — do not count
   it either way.)
2. **Call-log proof:** `TL_TRACE_IMPORTS=1` logs import *resolution*,
   not calls (04 §4's `_uprv_mapFile` warning applies verbatim:
   `_stat`/`_mmap` lines in the bind log, §5.3, are resolutions).
   To prove non-calls, grep the `tl-run: call …(` dispatch lines:
   no `call _open(`, `call _stat(`, `call _mmap(` (or their
   `$INODE64`, `fopen` spellings) with an `icudt`/brew-arm-ICU path
   argument between process start and exit. Any such line *without*
   an ICU path (executable/loader probing) is not a failure — record
   it, don't launder it.
3. **Syscall proof (optional, environment permitting):** `dtruss`
   (SIP may block it on this host) or `fs_usage`, filtered to the
   `tl-run` process, asserting zero `open`/`stat`/`mmap` syscalls
   whose path contains `icudt` or ends `.dat` after the image-load
   phase. Useful as a one-off audit; not a per-milestone gate.

Negative control worth one run: set `ICU_DATA=/nonexistent` and
confirm `icuinfo` still succeeds identically — linked-in data must
outrank a bogus custom-data dir for *system* data (04 §3, §5). If it
instead fails or slows into the filesystem, the search-order
implementation is not reaching step 2 (§7, row 5).

### 6.3 Node-level confirmation (second fixture)

Once Node reaches JS execution (`agents-node/20` M4), the same claim
at application level, goldens captured from the pinned bottle natively:

```sh
./tl-run "$NODE" -e "console.log(process.versions.icu, new Intl.NumberFormat('en-US').format(1234.5))"
# expect stdout: 79.1 1,234.5   (exit 0, ×3; NODE_ICU_DATA/ICU_DATA unset)
```

`process.versions.icu == "79.1"` proves Node's linked-in ICU (same
`libicuuc`/`libicudata` pair, reached via `libnode`'s
`@@HOMEBREW_PREFIX@@/opt/icu4c@79/lib/…` deps, 04 §5 rows 2–4) served
data; the `Intl` format exercises a real `udata_open` of locale data
from the blob, not just version reporting. Explicit `'en-US'` avoids
host-locale variance in the golden.

### 6.4 Optional Tier-2 probes

- **Concurrent first opens:** after single-threaded init (04 §6),
  two guest threads opening converters/collators concurrently;
  assert identical results to the single-thread golden ×100 runs
  (init-once spin is interpreted guest code — a hang here is a
  `umtx`/atomics bug, `agents-node/20` M2.1, not an ICU-data bug).
- **Static-archive variant:** a guest pre-linked against
  `libicuuc.a + libicudata.a` (04 §1: byte-identical blob, symbol
  already in-image) needs no dep load; claims B/C re-run unchanged
  minus §3. Only worth building if a corpus guest actually ships
  that way.

## 7. Failure-mode table

| # | Symptom in log/output | Likely cause | Discriminator |
|---|---|---|---|
| 1 | `unresolved import _icudt79_dat -> stub returning 0`, or `-> host` | Export never registered before binds: phase interleave (§3.1), `libicudata` not found (`cand=(null)`), or exports trie not walked (`g_exports_off==0` after `load_file`) | `DEBUG dep install=`/`cand=` for `libicudata`; `exports registered: 1` must precede the import line; `tl-run info` on `libicudata` shows the export |
| 2 | Correct guest line, but a *second* resolution later returns stub/host | `g_imports` cache poisoned by an early resolution (§3.3 step 1) | Count `import _icudt79_dat` lines: must be exactly 1, guest, after registration |
| 3 | Guest address, wrong value (off by small constant) | Bind addend misapplied (chained import vs per-bind double-count, unsigned addend), `agents-node/20` H1 | Compare logged address to same-run `actual+0xb50` from `DEBUG dep mapped`; error magnitude = the addend |
| 4 | Exit 126 garbage opcode at/near `…b50`, or fault reading blob | Slot branched through (§3.4), or blob segment not `add_region`ed / region table full silently dropping registrations | PC in crash line vs `…b50`; region count vs `MAX_REGIONS` cap audit (`agents-node/20` M0) |
| 5 | Slow run, then file `open`/`stat`/`mmap` calls appear (§6.2), or `ICU_DATA` bogus-dir control (§6.2) changes output | Linked-in header rejected → filesystem tier (04 §3 step 3); causes: wrong-version `libicudata` paired with `libicuuc`, knob env set, or a `.dat` shadowing via `ICU_DATA` | `call` lines with paths; unset knobs and rerun; verify `libicudata`/`libicuuc` versions match (both 79.1, §2) |
| 6 | Binds look right but ICU init misbehaves / crashes in `libicuuc` init | A dep's phase-2 failed midway but its initializers ran anyway — `load_guest_deps` currently ignores `dep_phase2`'s return (`agents-node/20` H5) | `DEBUG dep binds ok=0` or `unsupported bind opcode` for `libicuuc`; grep per-image, not just overall exit |
| 7 | Header-valid-looking bind, `udata_checkCommonData` fails in guest (ICU `ERR_NO_ICU`-style abort) | Blob bytes wrong: truncated segment copy (`filesize` vs `vmsize` 0x2004000 span, §2), or 79.x mismatch | `xxd` the *mapped* guest range vs file offset 0xb50; version fields per 04 §5 |
| 8 | Exit 139 right after a `call …__call_once…` line, no stdout | **Current blocker (§5.2):** guest callback handed to host `std::__call_once`. Hypothesis, not yet proven | Add the `pthread_once`-style intercept; if `icuinfo` then prints, confirmed. If it still dies there, dump host backtrace at the fault instead of re-guessing |

## 8. Out of scope

- The `.dat`/individual-file fallback and its cross-arch `stat`
  translation hazard: 04 §4 owns it; this doc's position is only
  "must not be reached in the default configuration" (§6.2 layer 1).
- Fixing `__call_once` callback bridging itself (§5.2/§7 row 8):
  owned by the host→guest callback work (`agents-node/20` M2.4);
  §6.1 is written to be rerun unchanged once it lands.
- App-data packages (`udata_setAppData`), timezone file overrides,
  ICU4X sub-package names (`icudt79l-brkitr`, …): 04 §3/§5; none are
  exercised by the default Node/`icuinfo` configuration.
- Per-image registry/`dladdr` visibility of the export (address →
  image queries): `agents-next/22` owns the registry this would hang
  off; claim A needs only the flat guest-export table (§3.2).

## 9. Sign-off checklist

- [ ] **A (bind):** §5.1 evidence reproduced — `import _icudt79_dat ->
      guest <actual+0xb50>` exactly once, after `exports registered: 1`;
      zero host/stub/unresolved lines for the symbol. *(Done live
      2026-12-26, 3/3 — re-verify after any loader refactor touching
      `dep_phase1`/`dep_phase2` ordering or `resolve_symbol`.)*
- [ ] **B (linked-in open):** §6.1 `icuinfo` exits 0 ×3 with the 79.1
      report; **or** §6.3 Node `Intl` golden matches. Blocked until
      the `__call_once` intercept (§7 row 8) lands.
- [ ] **C (no file I/O):** §6.2 layer 1 (success with no `.dat`
      existing) + layer 2 (no ICU-path `call _open/_stat/_mmap`
      dispatch lines); bogus-`ICU_DATA` control unchanged.
- [ ] Step/wall/MIPS recorded for the accepting run per
      `agents-node/20` §4.3 (N.B. `TL_MAX_STEPS` is per-`run_interp`
      until the cumulative counter lands there — report the watchdog
      wall as the total bound).
