# 49 — Integration Plan: Current `tl` → First Visible Window

> **Owner:** Agent 49/50 (integration plan). **Consumes:** `README.md` (current
> state), Agent 17 (frameworks/GUI scope), Agent 20 (integration contracts),
> Agents 06/07 (dyld binds, trampolines). **Deliverable of this plan:** a
> six-milestone path from today's console-only `tl` to one purpose-built arm64
> `.app` showing a real, closable window. **Non-goal:** arbitrary real-world
> apps. The gate fixture is ours, built for this plan; general compatibility
> is priced per-selector after M6 (see Risks).

---

## 1. Baseline: what `tl` does today (verified in source)

| Capability | State | Evidence |
|---|---|---|
| Load one thin/fat arm64 Mach-O **file** | ✅ | `load_file()` in `src/tl.c` picks the arm64 fat slice; scans `LC_SEGMENT_64`, `LC_MAIN`/`LC_THREAD`, chained fixups, classic dyld-info, symtab |
| Interpret AArch64, `LC_MAIN` register entry | ✅ | `run_mode()` sets `x0=argc, x1=argv, x2=envp, x3=apple`, stack `[argc][argv…][envp…][apple][NULL]`, `lr=0` sentinel, pc = entry |
| Import resolution | libSystem only, flat | `resolve_symbol()` does `dlopen("/usr/lib/libSystem.B.dylib")` + `dlsym`, else `RTLD_DEFAULT`, else a stub returning 0. All imports from `tl imports` are (mis)labelled `libSystem` |
| `LC_LOAD_DYLIB` handling | ignore | Recorded nowhere at load time; libraries never opened per-image |
| Guest→host calls | ✅ scalar/FP/variadic libSystem | `host_call_dispatch()` intercepts by PC == host fn pointer; `tl_host_call[_fp]` SysV gate in `src/host_call.s` |
| Guest threads | ✅ basic pthread | Host threads + per-thread guest stacks |
| `.app` bundles, `Info.plist` | ❌ | `load_file()` `fopen`s the path as a Mach-O file; a directory fails |
| crt1/dyld runtime beyond `LC_MAIN` | ❌ (README §What doesn't) | No `__mod_init_func` run, no real `apple` vector contents, guest `exit` goes straight to host `exit` |
| Objective-C / frameworks / runloop | ❌ | No `objc_msgSend`, no AppKit, no `NSApplicationMain` |

**Direction note (why this plan is tractable at all):** the host is Intel
x86_64 (`uname -m` → `x86_64`, macOS 15.8.5) and `tl` is an x86_64 process, so
host AppKit/Foundation/libobjc load **natively in-process** (x86_64 slice via
the dyld shared cache). The guest is the foreign arch (arm64, interpreted).
Agent 17 parts written for the opposite direction (broker process, IPC) are
therefore *not* needed for a first window: the bridge below is in-process,
and Agent 17's split-brain warnings (§3.2) still apply in full — they are the
reason M4/M5 exist as separate milestones.

## 2. Target fixture (built once, grows per milestone)

`tests-src/fixtures/HelloApp.app/` — a minimal arm64 ObjC app, build recipe
checked in beside it:

```
HelloApp.app/
└── Contents/
    ├── Info.plist            (CFBundleExecutable=HelloApp, CFBundleIdentifier=com.translationlayer.helloapp)
    └── MacOS/HelloApp        (clang -target arm64-apple-macosx13.0, -framework AppKit -framework Foundation)
```

`HelloApp` source stages: M1/M2 console `main`; M4 creates an `NSWindow`
titled `Hello from arm64` and closes it; M5 adds an `AppDelegate`
implementing `applicationDidFinishLaunching:` and `windowWillClose:`;
M6 calls `NSApplicationMain` and stays visible until closed.
Supporting fixture: `ConsoleApp.app` (pure C, M1/M2 only).

**Conventions for every milestone:** `make clean && make && make test` green
on the primary Intel host; transcript (and screenshot where gated) saved to
the milestone note; no GUI symbol may silently fall through to the
return-0 stub — it fails loudly with library+symbol (Agent 17 §1.2 doctrine);
`TL_TRACE_IMPORTS=1` on for all acceptance runs.

Sizes are relative. M4 and M5 are the long poles; M1–M3 are plumbing.

---

## 3. M1 — Bundle open (console exec) · size S

**Objective:** `tl-run Some.app` behaves exactly like `tl-run` on the bare
executable inside it. No GUI yet, no window expected.

**Changes (`src/tl.c`, `load_file()` / `main()`):**

1. If the path is a directory: read `Contents/Info.plist`, extract
   `CFBundleExecutable` (host `CFPropertyList` via CoreFoundation linked
   into `tl`, or a minimal key extractor — CF is preferred, no shelling out
   to `plutil`), resolve `Contents/MacOS/<name>` and load that file.
   Missing plist/executable → exit 126 naming the missing path.
2. `tl info` / `tl imports` accept a bundle path the same way.
3. Guest `argv[0]` remains the path exactly as typed (existing rule).
4. Regression: bare-file path, fat slice selection, and all `make test`
   goldens unchanged.

**Acceptance test (manual transcript, no screenshot):**

```sh
./tl-run tests-src/fixtures/ConsoleApp.app hello world
#   expect stdout: console-app argc=3 argv1=hello argv2=world ; exit 7
./tl-run tests-src/fixtures/ConsoleApp.app/Contents/MacOS/ConsoleApp hello world
#   expect identical output + exit 7 (bare path regression)
./tl info tests-src/fixtures/ConsoleApp.app        # exit 0, arm64 slice listed
./tl-run tests-src/fixtures/DoesNotExist.app       # exit 127
./tl-run tests-src/fixtures/BrokenApp.app          # exit 126, stderr names missing executable
make test                                          # all existing goldens exact
```

**Pass =** bundle and bare launches byte-identical; failures are 126/127,
never a crash or partial run.

## 4. M2 — crt1 → main (real dyld entry contract) · size M

**Objective:** a normally-linked arm64 binary (real `crt1.o`, not
`-nostdlib`) reaches its own `main` correctly — constructors, environment,
and orderly exit all under translation. This is the entry contract every
`.app` main will use; today's `hello.arm64` fixtures do not exercise it
(they effectively enter at `_main`).

**Changes (`src/tl.c` `run_mode()`):**

1. Audit the real crt1 `start` sequence against what `tl` supplies
   (dyld stack layout at `sp`, `x0–x3`, `apple` vector). Fill gaps:
   real `apple` entries (e.g. `__progname`-style keys) instead of
   `[NULL]`, correct 16-byte stack alignment at entry.
2. Run initializers crt1 does not run itself: `__DATA,__mod_init_func`
   array (and `__init` if present) in order, before jumping to entry —
   *unless* the audit shows guest crt1 already walks them, in which case
   record that and do not double-run.
3. Guest `exit`/`_exit`/`abort` intercepted in `host_call_dispatch`
   (today they call host `exit` and kill `tl` mid-flight): run guest
   `atexit` handlers, flush, longjmp back to `run_mode`, return the code
   as `tl-run`'s exit status.

**Acceptance test (manual transcript):** fixture `crt1probe` (arm64, libc
only) with a `__attribute__((constructor))`, `getenv("TL_MARKER")` read,
`atexit` handler, `exit(7)`:

```sh
TL_MARKER=present ./tl-run testdata/crt1probe.arm64 one
#   expect, in order: "ctor ran" / "main argc=2 argv1=one marker=present"
#                     / "atexit ran" ; process exit code exactly 7
TL_MARKER=present ./tl-run testdata/hello.arm64      # unchanged golden
make test                                            # incl. nostdlib + thread goldens
```

**Pass =** marker order `ctor < main < atexit`, exit 7 exact, zero
translator crashes, existing goldens untouched. **Stop condition:** if
guest crt1 turns out to require live dyld state (`__dyld` images,
`dyld3` closures) beyond a stack layout, stop and re-plan — do not
emulate dyld wholesale inside M2.

## 5. M3 — Framework resolution · size M

**Objective:** every framework/libobjc import of the HelloApp fixture
resolves to the correct **host x86_64** symbol, grouped by library, or the
load fails loudly before any guest instruction runs. No messaging yet.

**Changes:**

1. Parse and record `LC_LOAD_DYLIB`, `LC_LOAD_WEAK_DYLIB`,
   `LC_REEXPORT_DYLIB`, `LC_LOAD_UPWARD_DYLIB`, `LC_RPATH` in
   `load_file()` (today ignored). Expand `@executable_path`,
   `@loader_path`, `@rpath` against the bundle path from M1.
2. **Spike first (half-day gate):** tiny host x86_64 probe —
   `dlopen("/System/Library/Frameworks/AppKit.framework/AppKit")` on this
   macOS 15 host (frameworks are shared-cache-only; the on-disk binary is
   a broken symlink, `Versions/C/` has no executable file). If `dlopen` by
   install name works and `objc_getClass("NSWindow") != NULL`, use
   per-library `dlopen` handles. If not, link `tl` directly against
   AppKit/Foundation (`-framework AppKit -framework Foundation` in the
   Makefile) and resolve from those handles/`RTLD_DEFAULT` — same
   milestone, simpler build. Record which path was taken.
3. Replace the libSystem-only flat lookup in `resolve_symbol()` with:
   library-ordinal-scoped resolution (the ordinal is already decoded by
   the bind/chained-fixup code — stop discarding it), per-library handle
   cache, function-vs-data classification recorded per import (class
   references are *data* binds — needed by M4), weak imports → 0 with one
   `TL_TRACE_IMPORTS` line, strong misses → collected and reported
   together, load aborted with exit 126, nothing executed.
4. Embedded arm64-only dylibs/frameworks inside the guest bundle: reject
   by name (126). Only system frameworks with a host x86_64 slice that
   `tl` itself loads are in scope for this plan.

**Acceptance test (manual transcript):**

```sh
./tl imports tests-src/fixtures/HelloApp.app
#   expect grouped import list naming AppKit/Foundation/libobjc/libSystem
#   (not a flat "libSystem" label); compare against `otool -L` of the fixture
TL_TRACE_IMPORTS=2 ./tl-run tests-src/fixtures/HelloApp.app
#   expect every strong import logged with its library + host address,
#   ZERO imports resolved to the return-0 stub; any weak miss logged once
```

Fixture at this stage is still console-only: it may *reference* classes
(`objc_getClass` result printed) but must not message a host object yet.

**Pass =** import closure matches `otool -L`; resolution log shows no
silent stubs; a deliberately broken fixture (one bogus framework import)
exits 126 naming the symbol before running.

## 6. M4 — Host AppKit objects via msgSend bridge (guest → host) · size L

**Objective:** guest ObjC code messages *real host* AppKit objects:
`[[NSWindow alloc] initWithContentRect:…]`, `setTitle:`, `makeKeyAndOrderFront:`,
`close`, all through an intercepted `objc_msgSend`. This is the
split-brain core (Agent 17 §3.2) — guest object ≠ host object, bridged by
proxy table, never by passing raw pointers across.

**Design (bounded allowlist, not general ObjC):**

- **Proxy table.** Guest-visible `id`s are synthetic pointers into a
  bridge arena (registered guest region via the existing region
  machinery); each maps to a retained host object + its class name.
  Reverse lookup by host pointer for M5.
- **Selectors.** Guest `SEL`s are pointers to interned selector-name
  strings in the arena (host `sel_registerName` identity must never leak
  into guest memory, and guest identity must be stable for equality
  checks). `sel_registerName`/`sel_getUid` intercepted; translation is
  by string content.
- **Classes.** `_OBJC_CLASS_$_NSWindow` etc. (data binds classified in
  M3) are bound to bridge *class proxies*, not host `Class` pointers.
  `objc_getClass` intercepted → class proxy for the host class.
- **Dispatch.** `objc_msgSend`, `objc_msgSend_stret`,
  `objc_msgSend_fpret`, `objc_retain/release/autorelease`,
  `objc_alloc`/`objc_alloc_init` intercepted by name in
  `host_call_dispatch` **before** the generic host-call path (the generic
  path forwarding a guest proxy pointer into host `objc_msgSend` would
  corrupt the host runtime — explicitly forbidden). Receiver proxy →
  host object; args converted per the allowlisted signature table
  (hand-written entries: `initWithContentRect:styleMask:backing:defer:`
  with `NSRect` = 4×`double` marshalled from guest FP registers/stack to
  SysV `xmm`, pointer/BOOL/int pass-through, `NSString*` via
  constant-string conversion). Unknown selector/signature → loud abort
  naming class+selector+encoding, never a blind forward.
- **Constant strings.** Guest `@"…"` literals are guest-memory
  `__NSConstantString` structs. When one crosses as an `id` arg, read
  bytes/length from guest memory and substitute a cached host
  `NSString` (paired in the proxy table).
- **Lifetime.** Bridge `retain` on create, `release` forwarded to host;
  guest-side `release` decrements the ledger. Ledger printed at exit
  under `TL_TRACE_IMPORTS=1`; imbalance = test failure.

Allowlisted selectors for M4 (exactly these):
`alloc`, `initWithContentRect:styleMask:backing:defer:`, `setTitle:`,
`setReleasedWhenClosed:`, `makeKeyAndOrderFront:`, `orderFront:`,
`close`, `retain`, `release`, `autorelease`, `stringWithUTF8String:`,
plus the runtime functions above and C `NSLog` (variadic, already
handled by the printf-family path).

**Acceptance test (manual transcript; screenshot NOT gated this
milestone):** fixture `main` creates the window, sets title
`Hello from arm64`, makes it key/front, runs the host runloop in a
0.5 s timed mode (C API call, not yet `NSApp run`) so WindowServer can
display it, then closes and releases, exits 0.

```sh
TL_TRACE_IMPORTS=1 ./tl-run tests-src/fixtures/HelloApp.app
#   expect: bridge create lines (proxy -> host NSWindow retained),
#           title set, order-front, close, release; exit 0; no crash
#   repeat ×10: identical, ledger balanced each run
```

**Pass =** host window object created/ordered/closed through the bridge
with balanced refcounts across 10 runs; no host crash, no guest fault.
(Kill criterion: if the fixture's compiled code dereferences the
receiver's `isa`/ivars directly instead of messaging, the allowlist
assumption is wrong — stop and redesign the fixture/proxy, do not paper
over it with raw-pointer passing.)

## 7. M5 — IMP trampolines for delegate (host → guest) · size L

**Objective:** AppKit can call *back* into guest-implemented delegate
methods. Mirrors + trampoline IMPs + nested interpreter entry.

**Design:**

- **Mirror classes.** For each guest class proxied (fixture:
  `AppDelegate : NSObject`), register a real host class at bridge time
  via host `objc_allocateClassPair(NSObject, "TLBridge_AppDelegate")` /
  `objc_registerClassPair`. Guest instance creation
  (`[[AppDelegate alloc] init]` via guest libobjc, intercepted in M4)
  yields a proxy paired with a real mirror-class instance.
  `[NSApp setDelegate:proxy]` then retains a genuine host object whose
  `isa` host AppKit can dispatch on.
- **Trampoline IMPs.** Each allowlisted delegate selector gets a host
  IMP: a small C function per signature family
  (`void (id, SEL, id)` covers `applicationDidFinishLaunching:` /
  `windowWillClose:`; assembly stub only if a family needs register
  shapes C cannot express). The IMP: reverse-looks-up the guest proxy
  from `self`, marshals SysV args (`rdi/rsi/rdx…`) to guest x0/x1/x2…,
  **saves the outer guest context, swaps in a fresh one** (current
  `_Thread_local Cpu` + file-scope globals in `tl.c` are not re-entrant —
  snapshot/restore `Cpu` and step counter around the nested
  `run_interp`), calls the guest IMP address, marshals the return
  (`rax`→ guest `x0` and back per signature), restores outer context.
- **Exception containment.** Host `@try/@catch` around the nested call;
  a guest trap becomes a logged bridge abort, never an unwind through
  AppKit frames.

`TL_MAX_STEPS` accounting pauses during nested callback execution
(the budget belongs to the outer guest).

**Acceptance test (manual transcript):** fixture adds `AppDelegate`;
M5 harness drives callbacks from host C code directly (no runloop yet):
host sends `applicationDidFinishLaunching:nil` to the delegate proxy
and `windowWillClose:` to the window; guest implementations log and
set the title to `via delegate`; outer guest code then computes
`fib(10)` and prints it.

```sh
TL_TRACE_IMPORTS=1 ./tl-run tests-src/fixtures/HelloApp.app
#   expect: "guest delegate entered: applicationDidFinishLaunching:"
#           "guest delegate entered: windowWillClose:"
#           "outer resumed fib(10)=55"   (outer context survived nesting)
#           exit 0, no crash
```

**Pass =** both callbacks execute guest code on the host's initiative,
outer guest state/registers/step-count intact afterwards. A callback
that corrupts the outer context fails this milestone even if it logs
correctly.

## 8. M6 — Runloop and first visible window · size M

**Objective:** `NSApplicationMain` runs for real; the window is on
screen; closing it ends the process cleanly. **This milestone's gate is
the screenshot.**

**Changes:**

- Intercept `NSApplicationMain` / `+[NSApplication run]` in the bridge:
  set activation policy to regular, activate the app, then call host
  `NSApplicationMain`/`[NSApp run]` **on the current host (main) thread**
  from inside `host_call_dispatch`. The interpreter freezes there —
  guest stack lives on the host C stack — and resumes only when the
  runloop returns, or via M5 trampolines for delegate callbacks.
- Guest autorelease-pool push/pop → no-op tokens (the host runloop
  drains its own pools per iteration; two live pool systems would
  double-drain).
- `terminate:` / window close → runloop returns `0` → guest
  `NSApplicationMain` returns → guest `exit` path (M2) → `tl-run` exits
  with the guest's code.
- Raise the default step budget for app mode (AppKit init under an
  interpreter is millions of instructions; record actual steps/time to
  first frame in the milestone note).

**Acceptance test (manual + screenshot — the definition of this plan):**

1. From an interactive Terminal session:
   `./tl-run tests-src/fixtures/HelloApp.app`
2. Window titled **`Hello from arm64`** (title set by the M5 delegate)
   appears within 120 s (record actual time-to-window); traffic-light
   buttons present and responsive.
3. Capture: `screencapture -x testdata/helloapp-window.png` — attach to
   the milestone note. Human verifies title, label text, and that it is
   a real AppKit window (draggable, resizable).
4. Click the red close button → stderr shows
   `guest delegate entered: windowWillClose:` → process exits `0`
   within 2 s, no crash report.
5. Relaunch; Cmd-Q (or close) again — same result. Run the launch ×3
   total with a 180 s watchdog: no hang, no crash.
6. Regression: `make test` console goldens still pass.

**Pass =** visible window in screenshot + clean close-to-exit, three
times running. A window that appears but cannot close (or closes by
killing the process) **fails** M6 — runloop exit is part of the gate,
not a follow-up.

## 9. Dependency order

```
M1 bundle ──► M2 crt1 ──► M3 frameworks ──► M4 msgSend bridge ──► M5 IMP trampolines ──► M6 runloop → visible window
              (M1/M2 fixtures can be built before M1 code lands; M3 spike gates M4 design)
```

No milestone may borrow from a later one (e.g. M4 may not "temporarily"
pass a raw host `Class` pointer into guest memory). Each milestone's
fixture source is committed with that milestone so failures bisect to
one boundary.

## 10. Risks

| # | Risk | L×I | Mitigation / kill criterion |
|---|---|---|---|
| R1 | **Host-arch assumption breaks.** Plan needs an Intel x86_64 host whose AppKit has an x86_64 slice and `tl` runs natively. On Apple Silicon, `tl` would run under Rosetta and the framework-slice story changes entirely. | M×H | Pin the primary gate host (current i7/macOS 15.8.5). Record host+OS in every milestone note. Apple-Silicon support is a separate plan, not a tweak. |
| R2 | **Split-brain ObjC** (Agent 17 §3.2): `isa` derefs, direct ivar access, `isKindOfClass:` against the wrong runtime. | H×H | Proxy-only identity (M4), allowlisted selectors, loud failure per selector. Kill criterion stated in M4: compiled fixture code touching receiver internals → redesign, never raw-pointer passing. |
| R3 | **Signature coverage creep.** `NSRect` by-value, `stret` returns, FP args, varargs (`NSLog` already works) — each new selector is marshaling work, and method type encodings are sometimes absent for informal protocols. | H×M | Hand-written signature table for the allowlist; general `@encode` parser only as stretch. Unknown signature = named abort + coverage log, so cost is visible per selector. |
| R4 | **Constant strings & blocks.** Guest `__NSConstantString` handled in M4; blocks (`_NSConcreteStackBlock` invoke pointers are guest code; host APIs taking completion handlers) are *not* bridged. | H×M | Exclude every block-taking selector from the allowlist (no `enumerateObjectsUsingBlock:`, no async completions) until a block-proxy design exists. Documented, not stubbed silently. |
| R5 | **Re-entrancy vs. global state.** `tl.c` has one `_Thread_local Cpu` and file-scope loader/import state; nested delegate calls (M5) and runloop-callback nesting (M6) can corrupt the outer guest. | H×H | Context snapshot/swap in M5 with the `fib(10)` outer-resume assertion as the gate. No second guest image, no guest threads calling AppKit (main thread only) in this plan. |
| R6 | **Refcount/pool mismatch.** Host objects retained by the bridge, guest ARC releases, host autorelease pools vs. guest pool tokens — double-free or leak. | M×H | Single bridge ledger as source of truth; balanced-ledger assertion at exit (M4 ×10 gate); guest pool ops are no-ops (M6) so exactly one pool system drains. |
| R7 | **WindowServer/TCC identity.** The GUI session sees the `tl` executable, not the guest bundle: no guest Dock identity/bundle menu, activation and TCC attribution belong to `tl`. | H×M | Accept for the spike; state it in the milestone note and README. Never impersonate the guest bundle to host security services (Agent 17 §7). Per-app identity is a product decision after M6, not hidden plumbing. |
| R8 | **Exceptions crossing the bridge.** A guest trap or host `NSException` unwinding through the SysV gate / interpreter frames crashes AppKit far from the cause. | M×H | `@try/@catch` containment at every M5 trampoline and M6 runloop entry; guest faults become logged bridge aborts with selector+PC. |
| R9 | **Interpreter speed to first frame.** AppKit initialization is millions of guest instructions at ~10–50× slowdown; `TL_MAX_STEPS` defaults will trip. | H×M | App-mode budget raise in M6; record steps and wall-time per milestone from M4 on. If time-to-window exceeds the 120 s gate on the fixture, that is a recorded result (JIT is out of scope here), not a silent pass/fail fudge. |
| R10 | **Shared-cache-only frameworks.** On macOS 15 the framework binaries are not files (`AppKit` symlink is dangling; resolution is dyld-cache by install name). `dlopen` behaviour must be probed, not assumed. | M×M | M3 spike is a half-day go/no-go with a pre-decided fallback (link `tl` against the frameworks directly). |
| R11 | **arm64e/PAC guests.** Current `tl` strips/no-ops PAC; system-framework-adjacent fixtures built arm64e may carry authenticated pointers the chained-fixup path rejects. | M×M | Fixture is plain arm64 (`-target arm64-apple-macosx13.0`), no arm64e. Real arm64e `.app`s are out of scope until the interpreter's arm64e story exists. |
| R12 | **Safety surface grows.** Translated guest code now drives a real GUI session **as the `tl` process** (which never kernel-validates the guest signature, as today). | L×H | Existing README safety note applies unchanged and is repeated in the M6 note: build fixtures from own source only; first window is a demo milestone, not a store. |

## 11. Definition of done for this plan

M6's screenshot exists, shows `Hello from arm64` as a real AppKit
window, the close button runs guest `windowWillClose:` code and the
process exits 0 — three launches in a row, on the pinned Intel host,
with `make test` still green. Everything beyond that one window
(more selectors, blocks, Swift, real-world apps, Apple-Silicon hosts,
a JIT) is subsequent, separately-scoped work priced by the M4/M5
allowlist-and-coverage machinery, not by silently widening any
milestone above.
