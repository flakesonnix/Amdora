# 15 — Host `NSApplicationMain(argc, argv)`, step by step

Agent 15/50 (apps/GUI spike). Question: when a translated arm64 `.app`'s
`main()` eventually calls the **host x86_64** `NSApplicationMain`, what does
AppKit actually do, what does it require, and what can we prove on this Intel
Mac from a small x86_64 C program that `dlopen`s AppKit and calls it with a
dummy bundle?

**Verdict up front**

- `NSApplicationMain` is short: **find main bundle → pick principal class →
  `[principalClass sharedApplication]` → optionally load `NSMainNibFile` →
  `[app run]`** (which internally calls `finishLaunching`, posts the
  Will/Did-finish notifications, then spins the event loop). It effectively
  **never returns**: normal termination is an `exit(0)` inside
  `-[NSApplication terminate:]`.
- The main bundle is **not** derived from `argv[0]`. It is derived from the
  **real executable path** (dyld image 0 / `_NSGetExecutablePath`). Passing a
  fake-bundle `argv[0]` via `execve` does nothing — proved both directions
  below. A dummy-bundle broker must therefore physically place a host
  executable at `<Dummy>.app/Contents/MacOS/<exe>`.
- `NSPrincipalClass` is optional (default `NSApplication`); a nib is optional
  (programmatic UI is fine). A *bogus* principal name or a *named-but-missing*
  nib are both hard `exit(1)`s with an `NSLog` reason.
- Everything below was verified experimentally on this machine (Intel
  `x86_64`, macOS 15.8.5 `24H350`, Apple clang 17) from `/tmp/probe15/probe.c`,
  a pure-C harness that `dlopen`s AppKit/libobjc and runtime-registers its
  probe classes. Every GUI run was bounded by a built-in `alarm(4)` →
  `_exit(124)` plus an 8 s outer `subprocess` timeout (there is no `timeout`
  binary on this Mac). No window was ever created; loop entry is proved by
  timers firing and the process refusing to return.

---

## 1. Step-by-step: what the host call does

Observed order (macOS 15.8.5), with the probe subclassing `NSApplication`
so each message is visible. Public headers/docs alone would lead you to
expect "`finishLaunching`, then `run`"; the subclass trace shows `run` is
the outer call and `finishLaunching` happens *inside* it.

```
guest/host main()
 └─ NSApplicationMain(argc, argv)                       AppKit
     1. main bundle already resolvable (see §2)
     2. name = [[NSBundle mainBundle] infoDictionary][@"NSPrincipalClass"]
        cls  = name ? NSClassFromString(name) : NSApplication
        nil  → NSLog("Unable to find class: <name>, exiting"); exit(1)
     3. app = [cls sharedApplication]                   ← unconditional
        (wrong-type cls → unrecognized-selector exception → abort)
     4. if infoDictionary[@"NSMainNibFile"]:
            load that nib from the main bundle
            failure → NSLog("Unable to load nib file: <name>, exiting"); exit(1)
            (success would connect File's Owner/delegate outlets here)
     5. [app run]                                       ← our -run override logs first
         └─ -[NSApplication run] (super):
             6. [app finishLaunching]                   ← our override logs second
                 └─ super -finishLaunching:
                     · messages +sharedApplication again (singleton, same app)
                     · post NSApplicationWillFinishLaunchingNotification
                     · [delegate applicationWillFinishLaunching:]
                     · returns
             7. post NSApplicationDidFinishLaunchingNotification
                [delegate applicationDidFinishLaunching:]
             8. spin the main event loop (CFRunLoop, NSDefaultRunLoopMode,
                WindowServer/HID event source); blocks the calling thread
     9. …
 └─ -[NSApplication terminate:]  (later, e.g. Quit menu / programmatic)
     · [delegate applicationShouldTerminate:] if implemented
     · [delegate applicationWillTerminate:] + WillTerminate notification
     · exit(0)    ← inside terminate:; caller never resumes
```

Notes on the trace details:

- **Step 3 is a class message, not `alloc/init`.** The stack in the
  wrong-type experiment (variant 8) is `NSApplicationMain + 412` sending
  `+sharedApplication` to the principal class object. For an
  `NSApplication` subclass, the inherited `+sharedApplication` allocates
  the singleton *as the subclass* (`self` is dynamic), so a principal
  subclass needs no other instantiation hook.
- **Step 6 re-messages `+sharedApplication`.** `+[ProbeApp
  sharedApplication]` logged twice in every successful subclass run: once
  from `NSApplicationMain`, once from inside `finishLaunching`. Harmless
  (singleton), but a `+sharedApplication` override must be idempotent.
- **Will before Did, notification before delegate.** In every run our
  `NSNotificationCenter` observer printed before the delegate method of
  the same name fired — i.e. `finishLaunching` posts the WillFinishing
  notification and *then* sends `applicationWillFinishLaunching:` to the
  delegate; DidFinishing follows the same pattern after `finishLaunching`
  returns.
- **The delegate is nobody's gift.** With no nib, `delegate` stays `nil`
  unless *you* set it. Our working no-nib pattern was to set it inside
  the `+sharedApplication` override (between steps 3 and 6, the only
  window available). `+initialize`/`-init` of the principal subclass are
  the usual alternatives. If a valid nib *does* load at step 4, its
  outlet connections overwrite whatever you set at step 3.
- **Return value is unreachable in practice.** In no run did control
  return from `NSApplicationMain` (our post-call log never printed, nor
  did the `-run` post-super log). Clean quits exited `0` from inside
  `terminate:`; hung loops died by alarm at 124. Code after
  `NSApplicationMain(...)` in a template `main.m` (`return
  NSApplicationMain(argc, argv);`) is therefore dead code on the happy
  path — design a broker around *exit*, not return.

### Termination sub-sequence (observed)

| Trigger | Observed behaviour |
|---|---|
| `[NSApp terminate:nil]`, no delegate | `terminate:` never returns; process exits `0` |
| Same, delegate *without* `applicationShouldTerminate:` | delegate `applicationWillTerminate:` logs, then exit `0` inside the call |
| Same, delegate *with* runtime-registered `applicationShouldTerminate:` returning `0` | **`terminate:` returned, no WillTerminate, loop kept spinning** (alarm 124). Unexplained anomaly — see §5. Do not build on it; re-test with a compiled ObjC delegate before relying on `shouldTerminate` semantics. |
| Synchronous `terminate:` from inside DidFinish notification delivery, no delegate | Exits `0` immediately, still inside notification delivery |
| Synchronous `terminate:` during DidFinish, delegate present (shouldTerminate anomaly above) | Returns; delegate's DidFinish then fires; loop spins |

---

## 2. Bundle lookup: executable path, not `argv[0]`

Before `NSApplicationMain` is even called, `[NSBundle mainBundle]` already
resolves correctly from the **host executable's real path**:

| Real executable location | `mainBundle.bundlePath` | `bundleIdentifier` |
|---|---|---|
| `/tmp/probe15/runner` (loose) | `/tmp/probe15` (containing dir — a pseudo-bundle) | `(null)`, info dict empty |
| `/tmp/probe15/Dummy.app/Contents/MacOS/runner` | `/tmp/probe15/Dummy.app` | from its `Info.plist` (`com.example.probe15`) |
| Same `.app`, **no `Info.plist` at all** | `/tmp/probe15/Dummy.app` | `(null)`, info dict empty |

The discriminating experiments (using `subprocess` `executable=` so
`argv[0]` and the real file can differ):

- **Fake `argv[0]` into a bundle, real exe outside** (variants 2): dummy
  `Info.plist` with `NSPrincipalClass=ProbeApp` sits in `Dummy.app`, but
  the running file is `/tmp/probe15/runner` and `argv[0]` is
  `…/Dummy.app/Contents/MacOS/runner`. Result: main bundle =
  `/tmp/probe15`, principal absent → plain `NSApplication`. `argv[0]`
  was ignored for bundle purposes.
- **Real exe inside bundle, bogus outside `argv[0]`** (variant 3):
  `_NSGetExecutablePath` = `…/Dummy.app/Contents/MacOS/runner`, `argv[0]`
  = `/tmp/probe15/runner`. Result: main bundle = `Dummy.app`,
  `NSPrincipalClass=ProbeApp` honoured, `+[ProbeApp sharedApplication]`
  logged.

`argv` is not wholly ignored, though. `NSProcessInfo` after launch showed
(variant 11, `argv = ["/weird/fake/name", "-SomeFlag", "val", …]`):

- `processName` = `name` — basename of the *passed* `argv[0]`;
- `arguments[0]` = the **real executable path** (`/tmp/probe15/runner`),
  not the passed `argv[0]`; remaining arguments preserved verbatim.

And `CFBundleExecutable` in the dummy plist is **not** consulted by
`NSApplicationMain` (variant 13: `CFBundleExecutable=OtherName` with the
exe still named `runner` launches fine). Set it correctly anyway —
LaunchServices/`CFBundle` use it outside this one call.

**Consequence for the Translation Layer:** a host broker that wants a
chosen principal class cannot be steered by a guest-supplied `argv[0]`.
`tl`'s own binary would be image 0, its containing directory the
pseudo-bundle, principal defaulting to `NSApplication` with a nil
delegate — i.e. an empty app spinning forever. The broker executable
must physically live at `<Dummy>.app/Contents/MacOS/<anything>`, with
`<Dummy>.app/Contents/Info.plist` beside it. Copy, don't symlink (symlink
resolution by dyld was not tested).

---

## 3. Requirements (for the host call to launch at all)

From the experiments, the minimal contract is:

1. **A resolvable main bundle** — automatic from the exe path (§2). For a
   chosen principal you need a real `.app` layout on disk:
   ```
   Dummy.app/
     Contents/
       Info.plist            ← NSPrincipalClass here
       MacOS/runner          ← the HOST x86_64 broker executable (real file)
   ```
   Minimal `Info.plist` that worked:
   ```xml
   <?xml version="1.0" encoding="UTF-8"?>
   <plist version="1.0"><dict>
     <key>CFBundleExecutable</key><string>runner</string>
     <key>CFBundleIdentifier</key><string>com.example.probe15</string>
     <key>CFBundlePackageType</key><string>APPL</string>
     <key>NSPrincipalClass</key><string>ProbeApp</string>
     <!-- no NSMainNibFile key: no nib is loaded -->
   </dict></plist>
   ```
2. **`NSPrincipalClass` (optional key, strict value).**
   - Absent → `NSApplication` (variants 1, 4, 12 all launched; explicit
     `NSApplication` identical, variant 10).
   - Present-but-unresolvable (`NoSuchClassXYZ`) →
     `Unable to find class: NoSuchClassXYZ, exiting`, **exit 1**,
     before any `+sharedApplication` (variant 7).
   - Resolves but is not an `NSApplication` subclass (e.g. an
     `NSObject` subclass) → `+[Cls sharedApplication]: unrecognized
     selector`, uncaught exception, **abort (SIGABRT)** (variant 8).
     The class must respond to `+sharedApplication` — in practice be
     `NSApplication` or a subclass, registered in the *host* ObjC
     runtime before the call.
3. **No nib required.** Omitting `NSMainNibFile` entirely is a valid,
   silent configuration (all successful runs). But *naming* one creates
   a hard requirement: `NSMainNibFile=NoSuchNib` →
   `Unable to load nib file: NoSuchNib, exiting`, **exit 1**, after
   `+sharedApplication` and before `run` (variant 9). A present nib
   loading successfully was not tested (no compiled nib was produced);
   standard behaviour is loading from bundle resources and connecting
   the delegate outlet there.
4. **A delegate, if you want callbacks**, assigned by you before
   `finishLaunching` notifications matter — in a principal-subclass
   `+sharedApplication` override (verified), or via nib outlets.
   `NSApplicationMain` does not invent one.
5. **Main thread.** The harness calls from `main`'s thread; AppKit's
   main-thread requirement is standard and was not separately tested
   off-thread.
6. **Bounded execution in tests.** A successful launch *never returns
   on its own*. Always guard experiments with `alarm()`/outer timeout;
   there is no `timeout(1)` on stock macOS.

Not required by this call (observed): a correct `CFBundleExecutable`,
an `Info.plist` at all (defaults engage), any window, a WindowServer
window connection (no window was created in any run; AppKit still
launched, finished, and looped).

---

## 4. Experiments run (all in `/tmp/probe15`, this Mac)

Harness: pure C, `-arch x86_64`, `dlopen("/System/Library/Frameworks/
AppKit.framework/AppKit")` + `dlopen("/usr/lib/libobjc.A.dylib")`,
`dlsym("NSApplicationMain")`, classes `ProbeApp : NSApplication`
(overrides `+sharedApplication` — super via “superclass metaclass”, see
§5 — `-finishLaunching`, `-run`), `ProbeDelegate : NSObject`
(Will/DidFinish, WillTerminate, optional ShouldTerminate) and
`ProbeObserver : NSObject` registered with `objc_allocateClassPair` /
`class_addMethod` / `objc_registerClassPair` *before* the call. Observer
is registered for Will/DidFinishLaunching notifications pre-call, so
launch stages are visible even when principal/delegate are defaults.
`alarm(4)` → `_exit(124)`; outer Python `timeout=8`.

Note: AppKit exists only in the dyld shared cache here (the on-disk
`AppKit` symlink is broken); `dlopen` by install name still works —
verified.

| # | Setup (principal / nib / delegate) | Result |
|---|---|---|
| 1 | Loose exe `/tmp/probe15/runner`, no bundle, no plist | Main bundle = exe dir, principal `NSApplication`, delegate nil, Will→Did, sync terminate → exit 0 |
| 2 | `argv[0]` = fake `Dummy.app/…/runner`, real exe loose, plist only in dummy | Bundle/principal ignored `argv[0]`; defaults as #1 |
| 3 | Real exe in `Dummy.app`, `argv[0]` loose/bogus, `NSPrincipalClass=ProbeApp`, delegate set in `+sharedApplication` | Full trace: `+sharedApplication` → `-run` → `-finishLaunching` (Will: observer then delegate) → Did (observer then delegate) → loop |
| 4 | Exe in bundle, plist **without** `NSPrincipalClass` | `NSApplication` default, launch OK |
| 5 | As #3, delayed terminate (`performSelector:afterDelay:0.2`), delegate *with* `applicationShouldTerminate:`→0 | terminate returned, no WillTerminate, alarm 124 (§5 anomaly) |
| 6 | As #3, never terminate | Will/Did fire, then alarm 124 — loop entered and blocks |
| 7 | `NSPrincipalClass=NoSuchClassXYZ` | `Unable to find class: …, exiting`, exit 1, pre-launch |
| 8 | `NSPrincipalClass=ProbeDelegate` (NSObject subclass) | `+[ProbeDelegate sharedApplication]` unrecognized selector at `NSApplicationMain+412`, abort |
| 9 | `NSPrincipalClass=ProbeApp`, `NSMainNibFile=NoSuchNib` | After `+sharedApplication`: `Unable to load nib file: NoSuchNib, exiting`, exit 1, `-run` never entered |
| 10 | `NSPrincipalClass=NSApplication` explicit | Identical to default |
| 11 | Loose exe, `argv=["/weird/fake/name","-SomeFlag","val","--","x"]` | `processName=name` (argv0 basename); `arguments[0]`=real exe path; other args verbatim |
| 12 | Exe in `.app`, **no `Info.plist` file** | Bundle = `.app`, id null, `NSApplication` default, launch OK |
| 13 | `CFBundleExecutable=OtherName` ≠ real exe name, `ProbeApp` principal | Launches; key ignored by this call |

Termination cross-checks: with `applicationShouldTerminate:` removed
from the delegate, both sync and delayed `terminate:` produced
`applicationWillTerminate:` then exit 0 without returning (ProbeApp and
default cases). With no delegate, same exit-0-without-return.

### Reproducing

```sh
clang -arch x86_64 -Wall -o /tmp/probe15/runner /tmp/probe15/probe.c
python3 - <<'PY'   # argv0 and executable are independent knobs
import subprocess, os
env = dict(os.environ, PROBE_TERMINATE="delayed")  # sync|delayed|0
p = subprocess.run(["/tmp/probe15/Dummy.app/Contents/MacOS/runner"],
                   executable="/tmp/probe15/Dummy.app/Contents/MacOS/runner",
                   env=env, timeout=8)
PY
```

Bundle variants are one `plistlib.dump` + copy of `runner` into
`Contents/MacOS/` each. The harness source is `/tmp/probe15/probe.c`
(ephemeral — essentials: dlopen both libs, `dlsym` the dozen libobjc
entry points used, allocate/register the three classes, `alarm(4)`,
observe Will/Did, call `NSApplicationMain(argc, argv)`, log return).

---

## 5. Anomalies and harness traps (verified, unexplained where marked)

1. **`applicationShouldTerminate:` returning `NSTerminateNow` (0) via a
   runtime-registered delegate did not terminate.** `terminate:`
   returned, no WillTerminate, loop continued to alarm — both sync
   (during DidFinish) and delayed (loop spinning). Removing the method
   restored clean terminate→WillTerminate→exit(0). Suspect signature/
   encoding dispatch for this selector through our C-registered IMP,
   but *unverified* — treat guest/host `shouldTerminate` behaviour as
   untested until a compiled-ObjC delegate is tried.
2. **`-run` precedes `-finishLaunching`.** Docs shorthand ("called
   during launch at `-[NSApplication finishLaunching]`", SDK header)
   invites the wrong mental order. Empirically `NSApplicationMain`
   messages `run`; `run` calls `finishLaunching` (Will half), then sends
   DidFinish, then loops. Any interposition must hook accordingly.
3. **`NSProcessInfo` argv normalization** (§2): `arguments[0]` is
   rewritten to the real exe path while `processName` follows the
   passed `argv[0]`. A broker cannot hide its host path from
   `arguments[0]`, nor fake `processName` via exe placement alone.
4. **Class-method `super` from pure C needs the superclass *metaclass*.**
   First `ProbeApp` attempt used `objc_super{self,
   class_getSuperclass(self)}` (i.e. the `NSApplication` class object)
   for `+sharedApplication` and died with “unrecognized selector sent
   to class”. Passing `class_getSuperclass(object_getClass(self))`
   (NSApplication's metaclass) worked. Instance-method supers used
   `class_getSuperclass(object_getClass(self))` as usual. (Compiler-
   generated ObjC handles this for you; hand-rolled C harnesses don't.)

---

## 6. Implications for the Translation Layer

1. **Dummy-bundle argv tricks are dead.** Steering host AppKit to a
   guest-chosen principal requires a broker binary physically inside a
   dummy `.app/Contents/MacOS/`, with a translated/constructed
   `Info.plist`. `argv[0]`, `CFBundleExecutable`, and the guest's own
   plist on disk are all ignored by this call.
2. **Principal and delegate are host objects.** `NSPrincipalClass` must
   name a class in the *host* runtime (native `NSApplication`, or a
   host-registered subclass), and the delegate must be a host object
   set before WillFinish. Guest ObjC classes cannot be named here
   without the §3.2/§6 proxy machinery of `agents/17-frameworks-gui.md`
   — `NSClassFromString` on the host will simply not find them
   (variant 7's exit-1 path).
3. **Nibs are a hard edge.** A guest plist naming `NSMainNibFile` makes
   the host demand a loadable nib or exit 1 before `run`. Guest
   `.nib`s are serialized object graphs for the guest runtime; whether
   host AppKit can load one usefully is untested and, given §3.2 of
   agent 17, doubtful. Programmatic-UI guests (no nib key) are the
   only plausible launch shape.
4. **Loop/exit ownership.** Since `[app run]` blocks the broker's main
   thread inside the host event loop and normal quit is
   `exit(0)`-from-`terminate:`, a broker design must treat the GUI
   lifetime as a host-process lifetime (clean quit ⇒ broker exits 0;
   no return-code channel from `NSApplicationMain`). Interpreter-side
   “guest thread blocked in its own `run`” cannot be a native call on
   the interpreter thread without resumable stacks — the §5 broker/IPC
   discussion in agent 17 stands.
5. **Identity leaks.** `arguments[0]`, bundle identifier, and
   WindowServer/TCC attribution will describe the dummy bundle/broker,
   never the guest app. Any future GUI spike must present that honestly
   (cf. agent 17 §7), not spoof guest identity through plist forgery.
6. **The experiments generalise.** The same pure-C `dlopen` harness
   pattern (runtime-register classes, observe notifications, alarm-
   bound the loop) is reusable for probing `NSApplicationLoad`, modal
   loops, and activation policy on this machine without compiling any
   ObjC — subject to trap §5.4.

---

## 7. One-page summary

`NSApplicationMain(argc, argv)` on host macOS 15.8.5: resolve main bundle
from the **executable's real path** (never `argv[0]`; loose exes get a
pseudo-bundle on their directory) → read `NSPrincipalClass` (absent ⇒
`NSApplication`; unresolvable ⇒ log + `exit(1)`) → `[cls
sharedApplication]` (unconditional; non-`NSApplication` classes abort) →
load `NSMainNibFile` if the key exists (missing ⇒ log + `exit(1)`; no key
⇒ no nib, fine) → `[app run]` ⊃ `finishLaunching` (WillFinishing
notification, then delegate) → DidFinishLaunching (notification, then
delegate) → event loop blocks forever; `[NSApp terminate:]` →
WillTerminate → `exit(0)` inside the call, so `NSApplicationMain` never
returns. A dummy-bundle broker therefore needs a real host exe inside
`Dummy.app/Contents/MacOS/` plus a plist naming a host-registered
`NSApplication` subclass (which sets its own delegate), no nib key, and
an external timeout for every test run.
