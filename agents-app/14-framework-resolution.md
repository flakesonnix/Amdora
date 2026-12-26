# 14 — Framework resolution: extending `tl` import resolution beyond libSystem

Scope: how a guest arm64 Mach-O's imports from system frameworks
(`AppKit`, `Foundation`, `CoreFoundation`, `libobjc`, …) resolve to **host
x86_64** symbols. This document covers *resolution only* — `dlopen`/`dlsym`
plumbing, search order, caching, and the data-vs-function split. Making
guest ObjC objects, GUI sessions, or WindowServer work on top of resolved
symbols is other agents' work (`agents/17-frameworks-gui.md` is the
pessimistic survey; this agent deliberately does not re-litigate it).

Assumptions (verified against the tree on macOS 15.8.5, x86_64):

- Host process is x86_64 macOS; `tl` is already linked/loaded normally.
- Guest memory is identity-mapped in the host process, so a host pointer
  written into a guest GOT slot is a valid guest pointer (and vice versa).
- Guest code is *interpreted/translated by tl*, never loaded as native code.

## 1. Where `tl` is today

`src/tl.c:104-120` (`resolve_symbol`) is the whole resolver:

| Aspect today | Consequence |
|---|---|
| One hard-coded handle: `dlopen("/usr/lib/libSystem.B.dylib", RTLD_NOW\|RTLD_GLOBAL)` (`g_libsystem`, tl.c:109) | Any non-libSystem import (`_CFRelease`, `_NSApp`, `_OBJC_CLASS_$_NSString`) misses unless the host process happened to load that framework already |
| Fallback is only `dlsym(RTLD_DEFAULT, …)` | Success depends on what the embedding host binary linked — nondeterministic between `tl-run` invocations/environments |
| Cache key is the symbol name with one leading `_` stripped (tl.c:88-107); no library dimension | Same name from two libraries collides; first resolution wins forever |
| Misses are cached as `host_stub` (tl.c:112-119) | Cache poisoning: a failed lookup is indistinguishable from a real resolve, and a later lazy `dlopen` can never fix it. Worse, a *data* symbol misresolves to the address of `host_stub`'s code — the guest then reads machine code as if it were variable storage |
| No library ordinal anywhere: chained imports ignore `lib_ordinal`/`weak_import` (tl.c:321-325); classic binds ignore `SET_DYLIB_ORDINAL_*` | Two-level namespace is flattened before lookup even starts; weak imports cannot be distinguished from strong ones |
| Every resolved import is assumed callable (`import_name_for_pc`, tl.c:635-640, with the comment at tl.c:637 admitting the conflation) | Data addresses enter the dispatch table; any pc-equal alias returns the *first* name ever cached for that address |
| `tl-info` labels every undefined/chained symbol `libSystem` (tl.c:442, 1599-1600) | Misdiagnosis: framework imports look like libSystem imports in traces |

The extension below keeps the shape (one resolver, one cache, one lock) and
adds exactly three dimensions: **library ordinal**, **library handle cache**,
and **resolution state/kind**. Nothing else in the interpreter changes.

## 2. Principle: guest ordinal → host install name → host `dlopen`

The guest arm64 slice of AppKit/Foundation is never parsed or loaded as
code. Instead, for each library the guest declares, tl asks the **host**
dyld to load the same-named library into the host process. Host dyld picks
the slice matching the host process architecture — on an x86_64 host that
is the x86_64 (or x86_64h) slice, which is exactly what tl's SysV host-call
gate needs. There is no slice-selection API in `dlopen` and none is needed:

- On the supported host (x86_64), dyld *cannot* load an arm64 slice into
  the process; wrong-arch candidates simply fail `dlopen`.
- `tl` is an x86_64-host product (see `README.md`). An arm64 build would
  get arm64 framework slices and a mismatched ABI gate — out of scope,
  guarded by `#if defined(__x86_64__)` at startup rather than silently
  misbinding.

Verified empirically on this host (macOS 15.8.5, x86_64), because several
of these facts are load-bearing orderings, not folklore:

1. `dlopen("/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit", RTLD_NOW|RTLD_GLOBAL)`
   and the `Foundation`/`CoreFoundation` equivalents **succeed**, even
   though the files at those paths do not exist on disk (`Versions/C/`
   contains only `Resources/`, `XPCServices/`, `_CodeSignature/`; the
   `AppKit` symlink dangles). Host dyld transparently serves them.
2. `dlopen("AppKit", …)` (bare name) **fails**: `tried: 'AppKit' (no such
   file), '/usr/lib/AppKit' (no such file, not in dyld cache), …`. The
   shared cache is keyed by *full install-name path* — tl must synthesize
   `/System/Library/Frameworks/<F>.framework/<F>` itself (§4 step 4).
3. `dlopen("/usr/lib/libSystem.B.dylib", …)` succeeds with no file on
   disk, same mechanism as (1).
4. Darwin `dlsym` wants the name **without** the leading underscore:
   `dlsym(cf, "_CFRelease")` → NULL ("symbol not found");
   `dlsym(cf, "CFRelease")` → the real address. (This is why tl.c:106
   stripping one `_` works today; §5 keeps stripped-first ordering.)
5. After `dlopen(…, RTLD_GLOBAL)` of CoreFoundation,
   `dlsym(RTLD_DEFAULT, "CFRelease")` succeeds — global handles feed the
   flat fallback (§5 step 3). RTLD_LOCAL framework handles do not.

## 3. Library table: built from the `LC_LOAD_DYLIB` family

Before any bind is applied, walk the main image's load commands once and
assign each declared library a **1-based ordinal**, in declaration order.
This is dyld's ordinal: chained-import `lib_ordinal` and classic-bind
`SET_DYLIB_ORDINAL_*` values count libraries exactly this way. Positive
ordinals index this table; the special values are:

| Ordinal (signed) | Meaning | Resolution |
|---:|---|---|
| `0` | SELF | Guest image's own exports / already-bound self symbols — never host `dlsym` |
| `-1` | main executable | Same as SELF for the main image (§7 note) |
| `-2` | flat lookup | §5 steps 2–3 only (no scoped handle) |
| `-3` | weak lookup | Flat lookup; a miss writes 0 |
| `1..N` | `libraries[ordinal-1]` | §5 step 1 (scoped), then fallbacks |

Chained imports encode the ordinal as a **signed** bitfield
(`lib_ordinal : 8` in formats 1/2, `: 16` in format 3 —
`mach-o/fixup-chains.h`), so `0xF1…0xF0` in 8 bits means `-15…-16`;
sign-extend with `(int8_t)`/`(int16_t)`, don't treat as unsigned 241.
Classic binds carry it in `BIND_OPCODE_SET_DYLIB_ORDINAL_IMM` (opcode 2,
imm) and `BIND_OPCODE_SET_DYLIB_ORDINAL_ULEB` (opcode 3, uleb); the weak
flag is bit 0 of the flags imm in `BIND_OPCODE_SET_SYMBOL_TRAILING_FLAGS_IMM`
(opcode 1). Audit note: tl.c's classic-bind loop currently folds opcode 2
into a `type` variable (tl.c:286) — anyone applying §7 must re-check that
against `agents/06-relocations-dyld.md` §8 rather than assume it.

Which commands populate the table (all of them, in file order):
`LC_LOAD_DYLIB`, `LC_LOAD_WEAK_DYLIB`, `LC_REEXPORT_DYLIB`,
`LC_LAZY_LOAD_DYLIB`, `LC_LOAD_UPWARD_DYLIB`, including the macOS 15
`dylib_use_command` encoding (`TL_DYLIB_USE_*` flags in `src/macho.h:135-141`
mark weak/reexport/upward instead of distinct cmds). `src/macho.h` already
provides `tl_macho_dylib_at(img, index, &view)` / `tl_dylib_view_t`
(name, cmd, use_flags) — reuse it; do not write a second parser. `LC_ID_DYLIB`
is excluded (it is identity, not a dependency).

Per-entry semantics that resolution must respect:

- **Weak** (`LC_LOAD_WEAK_DYLIB` or use-flag): failing to open the library
  is *not* an error. Its symbols resolve as weak misses (§6).
- **Re-export** (`LC_REEXPORT_DYLIB` / use-flag): symbols of the re-exported
  library are reachable through the re-exporter's handle. `Foundation`
  re-exports CoreFoundation; `AppKit` layers on its sub-libraries. When a
  scoped lookup on the named library misses, search its re-export chain
  before falling back flat (§5 step 2). Opening parents with `RTLD_GLOBAL`
  (§4) usually makes this moot for `dlsym(RTLD_DEFAULT,…)`, but explicit
  chain search is deterministic where global-scope luck is not.
- **Lazy** (`LC_LAZY_LOAD_DYLIB`): don't open at table-build time; open on
  first symbol from that ordinal. (In practice most guests carry plain
  `LC_LOAD_DYLIB`s; lazy is rare. The state machine in §6 already handles
  "retry on next resolve", lazy just starts in UNTRIED.)
- **Upward** (`LC_LOAD_UPWARD_DYLIB`): prefer a library already loaded by
  the host/loader over opening a fresh copy — i.e. try `RTLD_DEFAULT`
  symbol search *before* opening the named path. Rare; note and move on.

Also collect the image's `LC_RPATH` commands (`TL_LC_RPATH`, path string at
`path.offset`) into a per-image list at the same walk. There is no rpath
parser in `macho.h` yet (only the cmd define, macho.h:120); this walk is
where it belongs. Per dyld rules, `@rpath` expansion for a dependency uses
the `LC_RPATH`s of the image *containing that load command* (for the main
executable, its own). When guest dylibs gain their own loading later, each
image carries its own rpath list and its own slice of the library table;
`@rpath` candidates try the loader image's rpaths first, then the main
image's, and that stacking is the only cross-image rule v1 needs.

## 4. Candidate search order for one library

Input: one `install_name` string from the library table (e.g.
`/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit`,
`@rpath/libfoo.dylib`, `/usr/lib/libSystem.B.dylib`). Output: a cached
`void *handle` or a recorded failure. Candidates are tried in this order;
the first successful `dlopen` wins and is cached forever (§6):

1. **Exact absolute install name.** If the name starts with `/`, try it
   verbatim. This covers the overwhelmingly common system case:
   `/usr/lib/libSystem.B.dylib`, `/usr/lib/libobjc.A.dylib`,
   `/System/Library/Frameworks/<F>.framework/Versions/{A,C}/<F>`. Dyld
   serves cache-only libraries at these paths (§4, cache note). Reject
   (skip, trace) absolute names outside the allowed roots — see Security
   below — a guest must not be able to aim `dlopen` at an arbitrary host
   path (`/tmp/evil.dylib` would run host-privileged initializers).
2. **`@executable_path/` and `@loader_path/` prefixes.** Replace with the
   guest executable's directory / the loading image's directory (canonical
   path of the Mach-O tl was invoked on — *not* tl's own host path).
3. **`@rpath/` expansion.** For each `LC_RPATH` of the loader image in
   order (then the main image's), substitute the rpath prefix: candidate =
   `<rpath>/<rest>`. An rpath entry may itself start with
   `@executable_path/`/`@loader_path/` (expand recursively, depth cap 3);
   nested `@rpath/` in an rpath is legal in dyld and handled by the same
   recursion. Typical guest shape: `@executable_path/../Frameworks`
   → `<App>.app/Contents/Frameworks/<rest>`.
4. **Synthesized system-framework paths.** If the name looks like a
   framework reference — bare leaf (`AppKit`), `<F>.framework/<F>` tail, or
   a basename matching a known tiers list — reconstruct from host roots,
   in order: `/System/Library/Frameworks/<F>.framework/<F>`,
   `/Library/Frameworks/<F>.framework/<F>`,
   `~/Library/Frameworks/<F>.framework/<F>`. (`Versions/Current/<F>`
   spellings are equivalent; dyld follows the symlink/cache alias either
   way — the top-level `<F>.framework/<F>` symlink form is verified
   working, §2 fact 1.) This step is what makes cache-only frameworks
   findable when the guest's install name is *not* already the full
   absolute path (§2 fact 2: bare names never hit the cache).
5. **`/usr/lib/<basename>`**, then `/usr/local/lib/<basename>`. This is
   dyld's own fallback for leaf names and the only sensible home for
   libraries whose install name was a bare leaf like `libfoo.dylib`.
6. **Operator override**: colon-separated `TL_FRAMEWORK_PATH` /
   `TL_LIBRARY_PATH` (tl's own env vars only). Explicitly *not* the guest's
   `DYLD_LIBRARY_PATH`/`DYLD_FALLBACK_LIBRARY_PATH` — guest environment
   must never steer host loading (SIP strips these for system binaries
   for the same reason).
7. **(Transparent) dyld shared cache.** Not a candidate and not a path tl
   constructs. Every `dlopen` above may be satisfied from the cache
   (`dyld_shared_cache_x86_64h[.*]` under the Preboot cryptex OS volume on
   macOS 15 — location varies by OS version, which is precisely why tl
   must never hard-code it). Consequences:
   - **Never pre-check `access()`/`stat()` on a candidate.** Cache-only
     libraries have no file at the install path (§2 facts 1, 3); a stat
     gate would reject every system framework on modern macOS. Attempt
     `dlopen`, read `dlerror()`, move on.
   - **Never parse the candidate file to pick a slice.** There may be no
     file, and slice choice is host dyld's job (§2).
   - The cache covers Apple's system libraries/frameworks only. A
     third-party framework bundled in a guest `.app` is a real file;
     step 3 finds it, and if it has no x86_64 slice `dlopen` fails with
     a CPU-type error — recorded as this library's failure (§8), *not*
     papered over by extracting anything from the cache. Apple cache
     binaries must never be bundled or extracted for redistribution
     (`agents/11-prior-art.md` §licensing; they are OS components).
   - The same install name can resolve to *different* candidates at
     different steps (a real file at step 3 vs. a cache image at step 4);
     first success wins, which is the intended precedence.

For each surviving candidate (after the Security filter):
`dlopen(candidate, RTLD_NOW | flags)` where flags are
`RTLD_GLOBAL` for candidates under system roots (steps 1, 4, 5 — makes
re-exported symbols visible to the flat fallback and to host ObjC class
registration; harmless for cache images which are effectively already
global) and `RTLD_LOCAL` otherwise (guest-bundle libraries must not
interpose host symbols). `RTLD_NOW` so missing *dependencies of the
dependency* surface at open time, attributed to this library, instead of
as a crash on first call. On failure capture `strdup(dlerror())` into the
library entry (only the *last* candidate's error is kept, plus a trace
line per candidate under `TL_TRACE_IMPORTS=2`); continue to the next
candidate regardless of failure flavour — "not found", "not in cache",
"wrong CPU type", and signature/library-validation failures are all
per-candidate verdicts, and a later candidate (in particular a system
synthesis at step 4) may still succeed.

### Security filter on candidates

`dlopen` executes the image's initializers with tl's privileges, so
candidate paths derived from guest-controlled strings need a policy:

- Absolute install names (step 1) and synthesized paths (steps 4–5) are
  admitted only under: `/System/Library/Frameworks/`,
  `/System/Library/PrivateFrameworks/`, `/usr/lib/`, `/usr/local/lib/`,
  `/Library/Frameworks/`. (PrivateFrameworks are admitted because real
  apps link them by absolute path; they get no stability promise, exactly
  as on a real Mac.)
- `@rpath`/`@executable_path`/`@loader_path` expansions (steps 2–3) are
  canonicalized (`..`/`.` collapsed, no symlink chasing beyond what
  `realpath` does for existing files) and admitted only if the result
  lies under the guest executable's directory or an admitted system root.
  A guest `.app`'s `Contents/Frameworks/` passes; an rpath of
  `/tmp/evil` canonicalizes outside both and is rejected.
- Operator env overrides (step 6) bypass the allowlist by explicit
  operator intent; trace-log them.

Note the limit of this filter: it bounds *which paths* load, it does not
make loading a guest-bundled x86_64 slice "safe" in general — that slice
is still third-party native code in tl's process, the same trust a real
host process grants a bundled framework. Gating guest-bundle `dlopen`
behind an opt-in knob is a lead-agent decision (§10); symbol *resolution*
mechanics are identical either way.

## 5. Symbol resolution order within a library

`resolve(ordinal, weak, macho_name, kind_hint)`:

1. **Scoped**: `dlsym(library_handle(ordinal), candidate)` for each name
   candidate (§5.1). This is the two-level-namespace lookup tl does not do
   today, and scoping it first is what stops a same-named symbol in a
   later-loaded library from shadowing the intended one.
2. **Re-exports, then other open libraries**: if the scoped library
   re-exports others, search those handles; then (flat-namespace guests
   and mis-recorded ordinals exist) each already-open handle in
   `LC_LOAD_*` order. Opening a new handle just for this step is *not*
   done — flat fallback must not pull AppKit into a pure-C guest that
   merely shares a symbol name.
3. **`dlsym(RTLD_DEFAULT, candidate)`** — catches already-global system
   symbols (verified §2 fact 5 for `RTLD_GLOBAL` handles) and whatever the
   host process legitimately has loaded.
4. **SELF exports** (ordinal 0 / −1 only, actually checked *before* step 1
   for those ordinals): the guest image's own export trie. Deferred with
   the exports work; until then SELF binds fall through to steps 2–3 and
   usually weak-miss/stub — flagged, not silently correct.

Weakness sources that turn a miss into a 0 instead of a stub/diagnostic:
the bind's own weak flag (classic flags-imm bit 0; chained
`weak_import`), ordinal `WEAK_LOOKUP` (−3), and a weak/`LC_LOAD_WEAK_DYLIB`
library (§3). Everything else is a strong miss (§6 table).

### 5.1 Name candidates

Mach-O symbols carry one leading `_`; Darwin `dlsym` expects none (§2
fact 4). Generate, dedup preserving order:

1. stripped (`CFRelease` from `_CFRelease`) — correct on Darwin;
2. as-is (`_CFRelease`) — harmless second try, correct on ELF-ish hosts;
3. `$`-prefix of each above, if the name contains a `$` version suffix —
   i.e. for `_printf$UNIX2003`: `printf$UNIX2003`, `_printf$UNIX2003`,
   `printf`, `_printf`. (Names with `$` appear in compat-suffixed exports like
   `…$UNIX2003` and ObjC/class-names like `_OBJC_CLASS_$_NSObject`, where
   the `$` is *not* a version separator — the prefix candidates simply
   miss and cost one extra `dlsym`. Never truncate at the *first* `$`
   blindly into the primary slot; that would turn
   `_OBJC_CLASS_$_NSObject` into `_OBJC_CLASS_` as the first try.)

Clear `dlerror()` before every `dlsym` and treat
`addr != NULL || dlerror() == NULL` as found (a symbol whose true address
is 0 is theoretical; POSIX sanctions the memcpy-to-`uintptr_t` conversion
tl already relies on — keep it).

## 6. Caching: handles, symbols, and misses

Two process-lifetime caches, both under the existing imports lock (dlopen
and dlsym both hold it — see reentrancy note in §9 pseudocode):

**Library handle cache** — the §3 table itself. Each entry stores
`install_name` (copied), `handle`, the winning candidate string, state
(`UNTRIED / OPEN / FAILED / WEAK_FAILED`), and the last `dlerror` text.
Rules:

- Open lazily on first scoped resolve from that ordinal (preserves
  dependency init order ≈ declaration order; a guest that never binds
  against AppKit never pays AppKit's load cost or side effects).
- `FAILED` (strong library) and `WEAK_FAILED` (weak library) are terminal
  for the process: binds against dead libraries resolve per-symbol
  through §5 steps 2–3 once, then cache the per-symbol verdict. Do not
  re-run the candidate loop per symbol — `dlopen` failure text is
  deterministic within a run.
- **Never `dlclose`.** Bound GOT values, host ObjC classes, and CF types
  handed to guest code all point into these images; unloading would
  dangle every one. The handle cache is intentionally leak-by-design,
  bounded by the guest's declared dependency count.
- Key the cache by ordinal/table slot, not by path string: two ordinals
  may name the same install name (weak + strong duplicates happen) and
  must share at most the handle — simplest correct v1: each ordinal opens
  independently; host dyld refcounts and returns the same image, so the
  only cost is a table slot. (Dedupe by install-name string behind the
  same lock later if a guest with many duplicate ordinals shows up.)

**Symbol cache** — replaces `g_imports[]` (tl.c:88-90). Key is
`(lib_ordinal_raw, exact_macho_name)` — the exact name, not the stripped
one, so `_foo` and `foo` imports from different libraries never alias.
Each entry stores: `addr` (NULL unless RESOLVED), `state`
(`RESOLVED / WEAK_MISS / STRONG_MISS`), `kind_hint` (§7), and a `warned`
flag for once-per-symbol diagnostics. Rules:

- **Misses are cached as states, not as `host_stub`.** This is the direct
  fix for today's poisoning (tl.c:117): the *bind writer* decides what a
  miss writes (§7 table) based on state+kind; the cache stores the
  verdict. `WEAK_MISS` is stable (weak semantics are defined as 0).
  `STRONG_MISS` is stable too *within a run* — libraries don't appear
  retroactively, except `LC_LAZY_LOAD_DYLIB`/`dlopen`-from-guest, both of
  which bump a per-library generation counter; a cached strong miss is
  retried only if its library's generation changed. v1 may simply never
  bump generations and document that guest `dlopen` support (separate
  agent) must.
- Cache growth: today's fixed 4096-entry array silently stops caching
  (tl.c:117) and degrades to re-`dlsym` per bind. Framework guests bind
  thousands of symbols (AppKit import counts are comfortably 4–5 digits);
  size the table from the guest's total import count at load or grow it.
  Linear scan is acceptable at v1 scale (`agents/07-trampolines.md` §5 has
  the same lock story) but the key must include the ordinal — that part
  is not optional.
- `import_name_for_pc` (dispatch reverse-lookup) becomes a *separate*
  small map populated only for callable entries (§7), keyed by host
  address, storing the entry index — not "first name with this address"
  (aliasing symbols like paired libc names must not mis-dispatch
  variadic handling; the slot-index trampoline design in `agents/07`
  supersedes this map entirely when it lands).

## 7. Data symbols vs function symbols

`dlsym` cannot tell them apart: both return an address, and that is all a
bind needs — the written *value* (`addr + addend`) is identical either
way. The kind matters only downstream, and conflating it is a live bug
class today (tl.c:637's own comment). Examples from a typical
Foundation/AppKit guest:

| Symbol | Kind | Guest usage |
|---|---|---|
| `_CFRelease`, `_CFStringCreateMutableCopy`, `_NSLog` | function | called via stub/LSP; pc == resolved addr must dispatch to host (§2 of trampoline design) |
| `_objc_msgSend` | function | ditto, libSystem/libobjc |
| `_kCFAllocatorDefault` | data (`extern const CFAllocatorRef`) | guest loads the GOT value (address of the variable), dereferences to read the allocator pointer |
| `_NSApp` | data (`id NSApp`) | guest reads/writes the variable through the bound address; AppKit writes, guest reads — must be real host storage |
| `_OBJC_CLASS_$_NSString`, `_OBJC_METACLASS_$_…` | data | address of the host `struct objc_class`; the host runtime owns that storage and identity must match what host code uses |
| `__error` (TLS cell) | data, special | wrapper-routed per `agents/08-libsystem-syscalls.md` #29; never generic-resolved |
| weak `_OBJC_CLASS_$_SomeClass` (OS-availability guarded) | data, weak | guest checks `!= NULL` before use — a stub address breaks the check |

### Rules

1. **Bind value**: resolved → `addr + addend` for both kinds (addend
   legitimately applies to data: symbol-plus-field-offset binds exist).
   No kind-based adjustment, ever.
2. **Weak miss** → write `0` (plus addend, which is 0 in practice for weak
   imports). Works for both kinds: function-pointer NULL checks and
   data-address NULL checks are both the guest's defined idiom. This is
   a *change* from today, where weak misses write `host_stub` and defeat
   data NULL checks.
3. **Strong miss, function** → write the dispatch stub (`host_stub` today;
   per-import trampoline slot when `agents/07` lands) so the call returns
   0 and execution survives to the trace line (existing contract,
   `agents/08` fallback section).
4. **Strong miss, data** → write `0` and trace once. Writing `host_stub`
   here hands the guest a pointer to tl's own text as "variable storage":
   reads return code bytes, writes fault on RX pages. A NULL data pointer
   faults at the guest's dereference with its own pc in the message —
   strictly more diagnosable, and no tl memory is exposed.
5. **Dispatch registration**: only `kind==FUNC` resolved entries enter the
   pc→import map. A data address must never be intercepted as a call
   target (branching *to* a data address is a guest bug and should fault
   as such, not dispatch a marshalled host call under a guessed name).
6. **Kind determination** (hint only — it never changes a resolved bind
   value, only miss handling, dispatch registration, and wrapper choice):
   - *From the bind site* (primary): classic binds know the slot's section
     from segment+offset — `S_SYMBOL_STUBS` ⇒ FUNC (the stub branches
     through the LSP; the bound value is only ever called).
     `S_LAZY_SYMBOL_POINTERS` ⇒ FUNC-leaning (could still be a data
     pointer materialised lazily — keep as hint, not fact).
     `S_NON_LAZY_SYMBOL_POINTERS` / `__got` ⇒ UNKNOWN (both kinds live
     there; this is the common chained-fixup case).
   - *From the symbol name* (secondary, for choosing wrappers/trace):
     `_OBJC_CLASS_$_*`, `_OBJC_METACLASS_$_*`, `_OBJC_IVAR_$_*`,
     `_OBJC_EHTYPE_$_*` ⇒ DATA, always. `_kCF…`/`_k…` constants ⇒ DATA-leaning.
     Everything else ⇒ no opinion.
   - *From the host image* (optional debug): `dladdr(addr)` + the image's
     segment map puts an address in `__TEXT` (FUNC-leaning) vs
     `__DATA`/`__DATA_CONST` (DATA-leaning). Useful for trace quality;
     never load-bearing — `dladdr` on cache images works, but segment
     introspection of a dyld-cache image is exactly the surface that
     changes between OS releases.
   - **TLS symbols are unsupported by this path.** Nothing in a bind says
     "thread-local", and a single static address is wrong for TLS storage
     regardless of what `dlsym` returns. Known TLS names (`__error`, …)
     must be wrapper-routed *before* generic resolution per agent 08;
     unknown TLS imports weak-miss/stub-and-trace like any other miss.
7. **Function pointers stored as values** (`__const` GOT entries holding a
   function address the guest passes to host code as a callback): with
   bind-value rule 1 the guest receives the real host address, and host
   code calling it calls host code — correct for host-implemented
   callbacks (e.g. a CF function pointer). The reverse direction (guest
   function passed *to* host code expecting a callable host pointer) is
   the trampoline page's problem (`agents/07`), not resolution's; this
   agent only guarantees the guest-visible value is the true host
   address, not a tl stub slot, for non-stub binds. (Consequently: do
   **not** "pre-emptively" bind every function import to a tl trampoline
   guest address — that breaks data binds, function-pointer identity
   comparisons in the guest, and rule 5's dispatch keying. Stub slots are
   for `S_SYMBOL_STUBS` entries whose only use is being called.)

## 8. Integration points in the current code

Concrete edit list, smallest-first (all in `src/tl.c` unless noted):

1. `resolve_symbol(sym)` (tl.c:104) → `tl_resolve2(lib_ordinal_raw, weak,
   name, kind_hint, &state)` returning `void*` (NULL on any miss; state
   out-param). Keep a thin `resolve_symbol(name)` wrapper = ordinal
   `FLAT_LOOKUP` for the guest-`dlsym` emulation at tl.c:576-581, which
   has no ordinal and must search flat.
2. Chained imports (tl.c:319-326): read `im->lib_ordinal` and
   `im->weak_import` from all three formats (1/2: 8-bit ordinal;
   3/`addend64`: 16-bit) and pass them in. Sign-extend per §3. This alone
   fixes Foundation/AppKit guests, which are overwhelmingly chained-fixup
   binaries.
3. Classic binds (tl.c:280-308): track current ordinal from opcodes 2/3
   and symbol-flags weak bit from opcode 1 alongside the existing
   `sym`/`addend` state; pass to `tl_resolve2`. (Audit tl.c:286 first —
   see §3 note.)
4. Bind writers (tl.c:292-298, 325, 388): stop writing `resolve_symbol()`
   results blindly; write via the §7 miss table:
   resolved→`addr+addend`, weak-miss→`addend`, strong-miss-func→stub,
   strong-miss-data→`addend`. `apply_indirect_fallback` (tl.c:374) has no
   ordinal source (indirect symtab carries none) — pass FLAT_LOOKUP and
   derive kind_hint from the section type it already examines
   (tl.c:379-380).
5. Library table build (§3) at load, reusing `tl_macho_dylib_at`
   (`src/macho.h:883`); rpath collection in the same walk. `g_libsystem`
   becomes ordinary table entry handling — the libSystem ordinal resolves
   through §4 step 1 like everything else; delete the special case.
6. `import_name_for_pc` (tl.c:121): restrict to FUNC entries; key by
   address→entry-index (§6).
7. `info_mode` / traces: print the library table (ordinal, install name,
   winning candidate, state) and per-symbol library attribution; delete
   the blanket `libSystem` label (tl.c:442, 1599-1600).

## 9. C pseudocode

Idioms match tl.c (static globals, one mutex, `g_trace_imports`). This is
the shape to implement, not a patch — names like `g_libs` are new.

```c
/* ----- types ----- */
typedef enum { TL_LIB_UNTRIED=0, TL_LIB_OPEN, TL_LIB_FAILED, TL_LIB_WEAK_FAILED } TlLibState;
typedef enum { TL_SYM_RESOLVED=0, TL_SYM_WEAK_MISS, TL_SYM_STRONG_MISS } TlSymState;
typedef enum { TL_KIND_UNKNOWN=0, TL_KIND_FUNC, TL_KIND_DATA } TlSymKind;

typedef struct {
    char       *install_name;   /* copied from tl_dylib_view_t.name */
    uint32_t    cmd;            /* LC_LOAD_* flavour, for weak/reexport */
    int         weak_link;      /* weak lib: open failure is non-fatal */
    int         reexport;
    int         lazy_load;
    void       *handle;         /* cached forever; never dlclose (§6) */
    char       *opened_path;    /* winning candidate, for traces */
    char       *err;            /* last dlerror(), owned */
    TlLibState  state;
} TlLibrary;

typedef struct {
    char       *name;           /* exact Mach-O name, e.g. "_CFRelease" */
    int32_t     lib_ordinal;    /* raw signed ordinal (§3) */
    void       *addr;           /* NULL unless state == RESOLVED */
    TlSymState  state;
    TlSymKind   kind;
    int         warned;
} TlImport2;
/* g_libs[] built once at load (§3); g_syms[] keyed by (ordinal, name) (§6) */

/* ----- §3: build the library table + rpath list ----- */
static int tl_fwk_build_libraries(const tl_macho_image_t *img)
{
    for (uint32_t i = 0; ; i++) {
        tl_dylib_view_t v;
        if (tl_macho_dylib_at(img, i, &v) != TL_MACHO_OK) break; /* end */
        TlLibrary *L = &g_libs[g_nlibs++];
        L->install_name = strndup(v.name, v.name_len);
        L->cmd          = v.cmd;
        L->weak_link    = (v.cmd == TL_LC_LOAD_WEAK_DYLIB) ||
                          (v.use_flags & TL_DYLIB_USE_WEAK_LINK);
        L->reexport     = (v.cmd == TL_LC_REEXPORT_DYLIB) ||
                          (v.use_flags & TL_DYLIB_USE_REEXPORT);
        L->lazy_load    = (v.cmd == TL_LC_LAZY_LOAD_DYLIB);
        L->state        = TL_LIB_UNTRIED;
    }
    /* LC_RPATH walk (no macho.h helper yet): for each TL_LC_RPATH cmd,
       copy the string at rpath_command.path.offset into g_rpaths[]. */
    return g_nlibs;
}
```

```c
/* ----- §4: candidate generation (order matters, §4 steps 1-6) ----- */
/* Fills out[] with up to max candidate strings (caller frees).
   loader_dir/exec_dir are the *guest* image dirs; system_only is set
   from the Security filter (reject absolute names outside roots). */
static int tl_fwk_candidates(const char *name, char (*out)[1024], int max)
{
    int n = 0;
    if (name[0] == '/') {
        if (tl_path_allowed_system(name))          /* step 1 */
            snprintf(out[n++], 1024, "%s", name);
    } else if (prefix_is(name, "@executable_path/")) {   /* step 2 */
        snprintf(out[n++], 1024, "%s/%s", g_guest_exec_dir,
                 name + strlen("@executable_path/"));
    } else if (prefix_is(name, "@loader_path/")) {
        snprintf(out[n++], 1024, "%s/%s", g_guest_loader_dir,
                 name + strlen("@loader_path/"));
    } else if (prefix_is(name, "@rpath/")) {             /* step 3 */
        const char *rest = name + strlen("@rpath/");
        for (int r = 0; r < g_nrpaths && n < max; r++) {
            char rp[1024];
            if (!tl_expand_prefix(g_rpaths[r], rp, sizeof rp)) continue;
            char cand[1024]; snprintf(cand, sizeof cand, "%s/%s", rp, rest);
            if (tl_path_allowed_guest(cand))
                snprintf(out[n++], 1024, "%s", cand);
        }
    }
    /* step 4: synthesized system framework paths (cache-only libs,
       §2 fact 2 — bare names never hit the cache without this) */
    char fw[128];
    if (tl_framework_leaf(name, fw, sizeof fw)) {   /* "AppKit" from any spelling */
        snprintf(out[n++], 1024, "/System/Library/Frameworks/%s.framework/%s", fw, fw);
        snprintf(out[n++], 1024, "/Library/Frameworks/%s.framework/%s", fw, fw);
        snprintf(out[n++], 1024, "%s/Library/Frameworks/%s.framework/%s",
                 getenv("HOME"), fw, fw);
    }
    if (name[0] != '/') {                            /* step 5 */
        snprintf(out[n++], 1024, "/usr/lib/%s", basename_of(name));
        snprintf(out[n++], 1024, "/usr/local/lib/%s", basename_of(name));
    }
    /* step 6: TL_FRAMEWORK_PATH / TL_LIBRARY_PATH entries appended by
       caller-supplied list; bypass allowlist, trace-logged. */
    return n;
}

/* Open-once (caller holds g_imports_lock). No stat() pre-checks (§4
   cache note): dlopen is the only existence test, and host dyld may
   answer from the shared cache for a path with no file. */
static void *tl_fwk_open_library(int lib_index)
{
    TlLibrary *L = &g_libs[lib_index];
    if (L->state != TL_LIB_UNTRIED) return L->handle;   /* OPEN or terminal failure */

    char cands[16][1024];
    int nc = tl_fwk_candidates(L->install_name, cands, 16);
    for (int i = 0; i < nc; i++) {
        int is_system = tl_path_is_system_root(cands[i]);
        dlerror();
        void *h = dlopen(cands[i], RTLD_NOW | (is_system ? RTLD_GLOBAL : RTLD_LOCAL));
        if (h) {
            L->handle = h; L->opened_path = strdup(cands[i]);
            L->state = TL_LIB_OPEN;
            if (g_trace_imports)
                fprintf(stderr, "tl-run: library[%d] %s -> %s\n",
                        lib_index+1, L->install_name, cands[i]);
            return h;
        }
        free(L->err); L->err = strdup(dlerror() ?: "dlopen failed");
        if (g_trace_imports >= 2)
            fprintf(stderr, "tl-run: library[%d] cand %s: %s\n",
                    lib_index+1, cands[i], L->err);
    }
    L->state = L->weak_link ? TL_LIB_WEAK_FAILED : TL_LIB_FAILED;
    return NULL;
}
```

```c
/* ----- §5.1: name candidates + one dlsym ----- */
static void *tl_dlsym_try(void *handle, const char *macho_name)
{
    const char *stripped = macho_name[0] == '_' ? macho_name + 1 : macho_name;
    char buf[512]; char *dollar = NULL;
    const char *cands[4]; int n = 0;
    cands[n++] = stripped;                       /* Darwin-first (§2 fact 4) */
    if (strcmp(stripped, macho_name) != 0) cands[n++] = macho_name;
    if ((dollar = strchr(stripped, '$'))) {      /* foo$UNIX2003 -> foo */
        size_t len = (size_t)(dollar - stripped);
        if (len < sizeof buf) { memcpy(buf, stripped, len); buf[len] = 0;
                                cands[n++] = strdup(buf); }
    }
    for (int i = 0; i < n; i++) {
        dlerror();
        void *p = dlsym(handle, cands[i]);
        if (p || dlerror() == NULL) return p;    /* found (addr may be 0 in theory) */
    }
    return NULL;
}

/* ----- §5/§6: the resolver. NULL + *out_state on any miss;
   the *bind writer* (§7) turns state+kind into the written value. ----- */
static void *tl_resolve2(int32_t ordinal, int weak, const char *name,
                         TlSymKind kind_hint, TlSymState *out_state)
{
    pthread_mutex_lock(&g_imports_lock);
    TlImport2 *e = tl_sym_cache_find(ordinal, name);
    if (e) { *out_state = e->state; void *a = e->addr;
             pthread_mutex_unlock(&g_imports_lock); return a; }

    void *addr = NULL;
    int lib_index = (ordinal > 0) ? ordinal - 1 : -1;

    if (lib_index >= 0 && lib_index < g_nlibs) {
        void *h = tl_fwk_open_library(lib_index);       /* §4, cached */
        if (h) addr = tl_dlsym_try(h, name);            /* §5 step 1: scoped */
        if (!addr && g_libs[lib_index].reexport)        /* §5 step 2a */
            addr = tl_dlsym_try_reexports(lib_index, name);
    }
    if (!addr && lib_index != 0) {                      /* §5 step 2b/3 */
        for (int i = 0; i < g_nlibs && !addr; i++)      /* other open handles, LC order */
            if (g_libs[i].state == TL_LIB_OPEN && i != lib_index)
                addr = tl_dlsym_try(g_libs[i].handle, name);
        if (!addr) addr = tl_dlsym_try(RTLD_DEFAULT, name);
    }
    /* ordinal 0/-1 (SELF): guest export-trie lookup goes here (§5 step 4) */

    TlSymState st = addr ? TL_SYM_RESOLVED
                  : (weak || ordinal == -3 || lib_is_weak(lib_index))
                    ? TL_SYM_WEAK_MISS : TL_SYM_STRONG_MISS;
    e = tl_sym_cache_add(ordinal, name, addr, st, kind_hint);
    if (addr && kind_hint == TL_KIND_FUNC) tl_dispatch_register(addr, e); /* §7 rule 5 */
    pthread_mutex_unlock(&g_imports_lock);
    *out_state = st;
    return addr;
}

/* ----- §7: bind writers use this, never the raw resolver result ----- */
static uint64_t tl_bind_value(int32_t ordinal, int weak, const char *name,
                              TlSymKind kind, int64_t addend)
{
    TlSymState st;
    void *a = tl_resolve2(ordinal, weak, name, kind, &st);
    if (a) return (uint64_t)(uintptr_t)a + (uint64_t)addend;      /* rule 1 */
    if (st == TL_SYM_WEAK_MISS) return (uint64_t)addend;          /* rule 2: 0 */
    if (kind == TL_KIND_FUNC) return (uint64_t)(uintptr_t)host_stub; /* rule 3 */
    return (uint64_t)addend;                                      /* rule 4: data -> 0 base */
}
```

Reentrancy caveat, inherited from today's resolver and worth stating in
the implementation commit either way: the imports lock is held across
`dlopen`, whose initializers run host code. If an initializer ever calls
back into guest code that resolves an import, it deadlocks. In practice
system-framework initializers don't call the guest, and the alternative
(drop lock, resolve per-library with `pthread_once`, re-check cache)
costs complexity for a case that cannot occur with system roots. Keep
the simple held-lock version for system libraries; revisit before
opening any guest-bundle library whose initializers are untrusted (§4
Security) — those are exactly the ones that might misbehave.

## 10. Failure modes, traces, acceptance

Trace lines (`TL_TRACE_IMPORTS=1`, existing env var), one per library
open and one per symbol resolution (misses once per symbol, via `warned`):

```
tl-run: library[3] /System/Library/Frameworks/Foundation.framework/Versions/C/Foundation -> .../Foundation
tl-run: library[4] @rpath/libfoo.dylib: no candidate succeeded (last: dlopen(...): image not found) -> weak
tl-run: import[CF] _CFRelease -> host 0x00007ff8… (CoreFoundation)
tl-run: import[2] _OBJC_CLASS_$_NSWindow -> host 0x00007ff8… (data, AppKit)
tl-run: [import-missing] AppKit _NSPanelThing stubbed -> 0 (bind site 0x…, calls so far 1)
```

Failure-mode checklist the implementation must survive:

- Guest links Foundation only, imports a CF symbol recorded against the
  Foundation ordinal (re-export flattening): scoped miss → re-export /
  other-open-handles step finds it in CoreFoundation's handle. Test this;
  it's the most likely real-world shape.
- Absolute install name with `Versions/A` vs `Versions/C` mismatch
  between guest era and host OS: exact candidate fails, step 4 synthesis
  (which does not pin a version letter) succeeds. This is why step 4
  exists independently of step 1.
- Guest-bundle framework with arm64-only slice: step 3 `dlopen` fails
  CPU-type; if no system synthesis matches, library is FAILED, its
  symbols weak/stub per §7, load continues, trace says why. Never crash.
- Weak framework absent entirely (`LC_LOAD_WEAK_DYLIB` +
  `weak_import` binds): all its symbols write 0; guest availability
  checks (`if (cls != nil)`) behave as on a real Mac.
- Duplicate ordinals / same install name twice: both table slots resolve;
  handles shared by dyld refcount; symbol cache keys differ by ordinal,
  which is correct (two-level semantics preserved).
- Symbol present in two libraries (interposition bait): scoped step 1
  wins over the flat fallback — this is the regression test for §5 order.

Smoke tests (extend `tests-src/`, clang cross-linked arm64 guests):

1. `cf_test`: arm64 guest linked `-framework CoreFoundation`, calls
   `CFStringCreateMutableCopy` + `CFRelease`, reads `kCFAllocatorDefault`
   through its GOT slot and passes it back. Output matches host run.
2. `found_test`: `-framework Foundation`, uses `[NSString stringWith…]`
   class (data bind `_OBJC_CLASS_$_NSString` non-NULL, dereferences to a
   live host class pointer) and `NSLog` (function dispatch). This also
   exercises §7 rule 1/5 separation: class binds must *not* appear in the
   dispatch map.
3. `weak_test`: guest with a weak import of a nonexistent class symbol
   and a weak `LC_LOAD_WEAK_DYLIB`: loads, binds 0, guest NULL-check
   branch taken, no trace-warning at `TL_TRACE_IMPORTS=1` for the weak
   case (weak exempt per agent 08), one warning for a strong miss twin.
4. `rpath_test`: guest + tiny bundled dylib (`@rpath/libt.dylib`,
   `LC_RPATH=@executable_path/../Frameworks`, fat binary with an x86_64
   slice): resolves via step 3, `RTLD_LOCAL`; rebuilding the dylib
   arm64-only flips it to the FAILED path above without crashing the run.
5. Cache-only proof: `appkit_test` linked `-framework AppKit` but only
   *resolving* (e.g. taking the address of `_NSApp` and printing whether
   non-NULL — no window creation, per scope fence): passes on a host
   where `Versions/C/AppKit` does not exist as a file, proving the §2/§4
   cache path end to end. Full GUI behaviour remains rejected-for-now
   per `agents/17`.

## 11. Open decisions for the lead agent

1. **Guest-bundle `dlopen` policy** (§4 Security): allow `@rpath` x86_64
   slices by default, behind `TL_ALLOW_HOST_DYLIB=1`-style opt-in, or
   system-roots-only in v1? Resolution mechanics don't care; trust model
   and library-validation failures do.
2. **`LC_LAZY_LOAD_DYLIB` eager vs on-demand**: pseudocode opens on first
   scoped bind (effectively eager for any used library). Truly lazy
   (open at first *call*) needs the trampoline slot to carry the ordinal —
   `agents/07` territory; don't build it here.
3. **Typed wrappers for framework functions**: resolution delivers host
   addresses; signatures with ObjC objects-by-value, `va_list` CF
   functions, or struct returns still want agent-08-style W/E tiers.
   Which CF/AppKit symbols get wrappers vs direct trampoline is a
   follow-up table, not a resolver feature.
4. **Private frameworks**: admitted by the allowlist (§4). If a guest
   depends on one, treat breakage across OS updates as expected upstream
   behaviour, not a tl bug — same contract as native.
