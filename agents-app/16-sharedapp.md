# 16 — `[NSApplication sharedApplication]`, `setActivationPolicy:`, `activateIgnoringOtherApps:` from a Non-Native Process (`tl`)

> **Owner:** Agent 16/50 (`agents-app` series). **Scope:** exactly three
> AppKit calls — `+[NSApplication sharedApplication]`,
> `-[NSApplication setActivationPolicy:]`,
> `-[NSApplication activateIgnoringOtherApps:]` (plus its macOS 14+
> replacement `-activate` where the headers force the comparison) — as
> they behave when the calling process is **not** the guest app natively
> launched, but `tl`: today a bare x86_64 CLI binary with no bundle, and
> in the proposed future a native `TranslationLayer.app` host wrapper
> (see `26-menubar.md`) running arm64 guest code through proxies.
> Covers the three things that decide whether these calls mean anything
> from `tl`: the **WindowServer session**, the **Dock-icon identity**
> (host executable name / host bundle, never the guest's), and
> **activation from the background**.
>
> **Assumption (single line):** both host shapes are documented — today's
> bare `tl` (§2, §6 probes) and a future bundled wrapper (§4, §7) —
> because the series contains both; whichever ships, the identity and
> activation conclusions key off the *host* process, not the guest.

---

## 0. TL;DR

| Question | Answer |
|---|---|
| What does `sharedApplication` create inside `tl`? | A real `NSApplication` singleton **for the `tl` process** (if host AppKit is ever loaded) — `NSApp`, with `tl`'s process name, `tl`'s (absent) bundle, `tl`'s session. It is never the guest app's application object (§1.1). |
| Initial policy of bare `tl`? | **`NSApplicationActivationPolicyProhibited` (2)** — no Dock icon, no menu bar, may not activate. This is the documented default for unbundled executables, and a probe binary named `tl` measured exactly `2` (§4, §6). A bundled wrapper without `LSUIElement` starts at `Regular` (0). |
| Does `setActivationPolicy:` work at runtime from `tl`? | **Yes, in both directions** (any policy → any policy, macOS 10.9+). Returns `YES` **iff the policy actually changed** to a valid value; re-setting the current value or an invalid enum returns `NO` and changes nothing (§1.2, probe table in §6). |
| Does `activateIgnoringOtherApps:YES` steal focus from `tl` launched in the background? | **Not by itself, on the measured system.** From a shell/agent-launched background process in an Aqua session, `YES` (and `-activate`, and `unhide:`) had *no observable effect* until a window had been created and ordered front; after that, the frontmost app switched to the probe. The call is async/`void` — and `[NSApp isActive]` still read `NO` 0.5 s later even while `frontmostApplication` was the probe (§5, §6). |
| Whose name/icon does the Dock show? | **The host's.** Bare `tl-run`: label `tl-run`, `bundleIdentifier = nil`, generic icon. Bundled wrapper: its `CFBundleName` / `CFBundleIdentifier` / icon file. The guest's name, icon, and bundle ID never transfer (§4). |
| Can the guest's trio be bridged naively? | The three selectors themselves are scalar-only and trivially marshalable — but the guest's next typical step, `app.delegate = <guest object>`, crosses into the split-brain runtime wall (`agents/17-frameworks-gui.md` §3.2), and AppKit calls must land on `tl`'s main thread, which is busy interpreting (§5.3, §7). |
| Recommendation | **v1:** keep loud-reject for AppKit-linked guests; close today's lazy-`dlopen` hazard that would silently pull host AppKit in (§7.1). **v2 headless:** guest-side stub singleton that records policy/activation and touches no host AppKit (§7.2). **Wrapper/broker:** real host `NSApp` created once by native wrapper code, guest calls proxied by handle, identity honestly the wrapper's (§7.3). |

---

## 1. The three calls, natively

Typical guest `main` shape these calls appear in (explicit or via
`NSApplicationMain`, which does step 1 for you):

```objc
NSApplication *app = [NSApplication sharedApplication];   // == NSApp
[app setActivationPolicy:NSApplicationActivationPolicyRegular]; // often
                                                                // unnecessary:
                                                                // LSUIElement absent
                                                                // ⇒ already Regular
[app activateIgnoringOtherApps:YES];                       // often unnecessary:
                                                                // LS `open` launches
                                                                // frontmost already
app.delegate = delegate;                                    // ← the breaking step
[app run];
```

Every "often unnecessary" in that sketch is a LaunchServices fact that
**`tl` bypasses**: `tl-run Guest.app/…/Guest` is a shell `exec`, not an
`open`. No LS registration, no frontmost launch, no plist-derived
initial policy — unless `tl` itself reads the guest plist and applies
it to the host app (§7).

### 1.1 `+[NSApplication sharedApplication]`

- Class method; creates the singleton on first use (`[[NSApplication
  alloc] init]` internally, honouring an `NSPrincipalClass` subclass
  when reached via `NSApplicationMain`) and publishes it as the global
  `NSApp`. Subsequent calls return the same object. There is exactly
  one per process — `tl` cannot hold one `NSApplication` per guest, and
  a second guest run is a second `tl` process.
- Creation is **in-process object construction**. A non-`nil` result
  proves only that AppKit code ran; it is not proof a WindowServer
  connection exists (the SkyLight connection is opened lazily by
  window/activation machinery — see §3). Never use `sharedApplication
  != nil` as a GUI-session smoke test.
- Must be called on the **main thread** (AppKit is main-thread-only;
  singleton creation from a worker thread is the classic source of
  "works in the probe, corrupts under load" bugs). In native apps this
  is automatic; inside `tl` it is a design constraint (§5.3).
- At init, AppKit seeds the initial activation policy from the
  **main bundle's** `LSUIElement` / `LSBackgroundOnly` — the *host*
  main bundle, i.e. `tl`'s (absent) plist or a wrapper's plist
  (`25-infoplist-keys.md` §7). The guest bundle plays no role.

### 1.2 `-[NSApplication setActivationPolicy:]`

Enum (`NSRunningApplication.h` in the macOS SDK):

| Value | Name | Dock | Menu bar | Can activate / show windows |
|---|---|---|---|---|
| 0 | `NSApplicationActivationPolicyRegular` | ✅ | ✅ | ✅ ordinary app (default for bundled apps without `LSUIElement`) |
| 1 | `NSApplicationActivationPolicyAccessory` | ❌ | ❌ | Programmatically, or by clicking its window (the `LSUIElement=1` shape) |
| 2 | `NSApplicationActivationPolicyProhibited` | ❌ | ❌ | ❌ may not create windows or be activated (the `LSBackgroundOnly=1` shape; **also the default for unbundled executables** — SDK header comment, confirmed by probe §6) |

Contract details (`NSApplication.h`): "Attempts to modify…" — in
10.9+ any policy may be set (pre-10.9, `Accessory` could not be set at
runtime). Returns `BOOL`. Measured return semantics on macOS 15.8.5
(§6, probe 4): **`YES` iff a valid new policy was actually installed;
`NO` if the requested value equals the current policy or is invalid**
(99 → `NO`, policy unchanged). So callers must not read `NO` as
"policy is not what I asked for" — re-setting `Regular` on an
already-`Regular` app returns `NO` while the policy *is* `Regular`.
Log `(requested, returned, activationPolicy)` triples, never the
`BOOL` alone.

Runtime flipping is real and immediate: a `Prohibited` bare executable
becomes a Dock-visible `Regular` app in-process (probe: `setRegular=1,
policy=0`), gaining a Dock tile and menu-bar eligibility under the
**host's** name/icon (§4). The inverse (→ `Accessory`/`Prohibited`)
removes Dock presence live. This is the public replacement for the
Carbon-era `TransformProcessType` dance — do not reach for private
`CPS*` foreground-operation APIs (§7.3).

### 1.3 `-[NSApplication activateIgnoringOtherApps:]`

- `void` return, **asynchronous**: it posts an activation request to
  WindowServer/LaunchServices; there is no success value to check.
  Header semantics: `NO` activates only if no other app is currently
  active (in a normal Aqua desktop session something — Finder, a
  browser, `tl`'s own invoking terminal — always is, so `NO` is
  normally a no-op); `YES` activates regardless.
- The SDK header on this machine marks it
  `API_TO_BE_DEPRECATED("…Use NSApp.activate instead.")` and defines
  the replacement `-activate` (macOS 14+): a **cooperative** model in
  which the currently active app is expected to yield
  (`yieldActivationToApplication:`), and "you shouldn't assume the app
  will be active immediately… the framework also does not guarantee
  that the app will be activated at all." Guest binaries built against
  older SDKs send the old selector string forever — selector names are
  ABI — so `tl`'s proxy layer must accept `activateIgnoringOtherApps:`
  regardless of what the host side ultimately sends (§7.3). On
  macOS 15.8.5 the old selector still functioned (post-window frontmost
  switch, §6); deprecation ≠ removal, but new host code should prefer
  `-activate` and accept the semantic change consciously.
- Activation ≠ key window ≠ main window. A background app can order a
  window front *behind* the active app (window visible, app inactive);
  activation is what moves keyboard focus. Guests routinely call all
  three in sequence — order matters (§5.2).

---

## 2. Where `tl` stands today (evidence)

- `Makefile`: `tl` is built `clang -arch x86_64 … -o tl src/tl.c
  src/host_call.s -ldl` — **no AppKit/CoreFoundation link, no bundle,
  no Info.plist, no codesign step** (identity analysis in
  `33-tcc.md` §1). `tl-run`/`tl-info`/`tl-list-imports` are byte copies
  (`cp tl tl-run`, …).
- `src/tl.c` mode dispatch is itself by **argv[0] basename**
  (`tl-info`/`tl-list`/`tl-run` substrings, `main()` ~line 1599) — the
  same basename that becomes the process/Dock name (§4). Identity and
  CLI mode are both "whatever the copy is called."
- Symbol resolution (`resolve_symbol()`, ~line 106) lazily `dlopen`s
  every guest `LC_LOAD_DYLIB` recorded in `g_libs` (~line 247) and
  `dlsym`s misses against `libSystem`, `RTLD_DEFAULT`, then those
  guest libraries; unresolved imports fall back to `host_stub`
  returning `0` (~line 123). Consequence for this trio: a guest linked
  against host-loadable (x86_64-slice) AppKit would, on first miss,
  pull real host AppKit into the `tl` process and start resolving
  `_OBJC_CLASS_$_NSApplication` / `objc_msgSend` to host symbols —
  silently, with none of §5/§7's preconditions checked. `README.md`
  already declares GUI unsupported; the loader should say so loudly
  instead (§7.1).
- Guest threads are real host pthreads (`pthread_create` interception,
  ~line 549; `guest_thread_entry`, ~line 1517) and the interpreter
  runs on `tl`'s main thread. There is no host `CFRunLoop`/`NSApp`
  loop anywhere in the process today.

---

## 3. WindowServer session: the prerequisite nobody can code around

`sharedApplication` the object is cheap; everything the trio is *for*
(Dock tile, menu bar, frontmost switch, key window) is a conversation
with WindowServer (SkyLight) on behalf of a process in a **GUI
(Aqua) session**, negotiated from the process's audit token
(code signature + bundle identity — `agents/17-frameworks-gui.md`
§5). Facts that follow:

- **Session check (what the probes ran in):** `launchctl print
  gui/$(id -u)` → `type = login`, `session = Aqua`, creator
  `loginwindow`, `asid = 100003` (uid 501 on the probe machine).
  A process outside the `gui/<uid>` bootstrap namespace — SSH login,
  a `launchd` daemon job, another user's fast-user-switched session —
  has no Aqua session to activate in: SkyLight connections fail,
  windows cannot be ordered, and activation requests go nowhere.
  (Connecting itself is not TCC-gated and prompts for nothing;
  failures are session failures — `33-tcc.md` §3.)
- **Per-session, not per-machine:** WindowServer is per Aqua session.
  `tl` running in session A can never activate a window in session B,
  and there is no API in this trio to choose one.
- **Preflight, don't assume:** before any brokered-GUI work, `tl`
  should verify a live GUI session (bootstrap namespace `gui/<uid>`
  present *and* a workspace query such as `frontmostApplication`
  answering) and fail with one honest line —
  `tl-run: no WindowServer (Aqua) session available; guest GUI unsupported here`
  — rather than letting AppKit degrade into silent no-op windows.
  `frontmostApplication == nil` alone is not a reliable detector
  (loginwindow itself can be frontmost); treat the pair together.

In short: the trio is only meaningful for a process that is already a
citizen of an Aqua session. `tl` launched from a terminal in that
session qualifies as a *background citizen*; `tl` launched by `sshd`
or a daemon does not qualify at all, and no activation policy fixes it.

---

## 4. Dock icon identity: always the host's name/bundle

The Dock tile (and Cmd-Tab entry, menu-bar app name, and every
"X would like to…" attribution) is rendered from the *running
process's* LaunchServices record: localized name + icon + bundle ID,
plus the runtime image if the app sets one. There is no API in this
trio — or anywhere public — to adopt another bundle's identity, and
`agents/17-frameworks-gui.md` §7 forbids trying (no impersonation of
the guest to WindowServer/TCC/LS).

Measured identity fields (probe §6; macOS 15.8.5, x86_64):

| Field | Bare `tl` (named `tl`, no bundle) | Same code, bundled (`CFBundleIdentifier=org.example.tlprobe`, `CFBundleName=TlProbe`, direct exec) | Guest's own values |
|---|---|---|---|
| `[[NSBundle mainBundle] bundleIdentifier]` | `(null)` | `org.example.tlprobe` | `com.guest…` — **not** adopted |
| `[[NSBundle mainBundle] bundlePath]` | executable's directory | the `.app` path | guest `.app` path — reachable only as data `tl` reads itself |
| `currentApplication.bundleIdentifier` | `(null)` | `org.example.tlprobe` | — |
| `currentApplication.localizedName` | `tl` (executable basename) | `TlProbe` (`CFBundleName`) | — |
| `[[NSProcessInfo processInfo] processName]` | `tl` | `tl` (executable filename, unchanged) | guest argv[0] is guest-side only |
| Initial `activationPolicy` | **2 Prohibited** | **0 Regular** (no `LSUIElement`) | guest `LSUIElement` ignored unless `tl` applies it |
| `applicationIconImage` | non-nil, 128×128, 1 rep (generic) | non-nil, 128×128, 1 rep (generic — probe bundle shipped no `.icns`) | guest icon **not** picked up |

Consequences, each load-bearing for a multi-guest host:

1. **Copy-name is identity.** `tl`, `tl-run`, `tl-info` are the same
   bytes with three Dock labels and three process names. A guest run
   via `tl-run` shows a `tl-run` tile; renamed copies mint distinct
   tiles. A shipped wrapper must therefore have **one** stable
   executable name inside **one** bundle (identity keys per
   `25-infoplist-keys.md` §9.1: `CFBundleIdentifier`, `CFBundleName`,
   `CFBundleIconFile`, `CFBundleExecutable` agreeing), or the Dock
   story is untestable.
2. **`applicationIconImage` is cosmetic only.** Setting
   `NSApp.applicationIconImage = <guest icon>` or customising
   `NSApp.dockTile` (badge/content) changes pixels, not identity:
   bundle ID, TCC designated requirement, LS registration, menu-bar
   name, and About panel all still answer for the host. If ever used,
   do it as honest labelling ("host running guest X"), never as
   guest-impersonation art.
3. **Running-app tiles are per-process.** Sequential `tl-run` guests
   each mint a fresh tile under the same host name (and, bare, the
   same `nil` bundle ID — LS/Dock coalescing keyed on `(null)` is
   exactly why a real bundle ID matters for a wrapper). Quit/close
   semantics belong to the wrapper delegate, not this trio (§7.3).
4. **Guest `LSUIElement` does not apply itself.** A guest agent app
   (`LSUIElement=1`) run under bare `tl` starts `Prohibited` (2), not
   `Accessory` (1); a guest Regular app also starts `Prohibited`. If
   `tl` ever brokers a real `NSApp`, it must *read* the guest plist
   and consciously seed the host policy (§7.3) — and even then the
   Dock/menu consequences are the host's.

---

## 5. Activation from the background

### 5.1 Three different "backgrounds" — do not conflate them

| launched from | Aqua session? | Frontmost at start? | Initial policy (bare `tl`) | Trio outcome |
|---|---|---|---|---|
| Terminal / agent shell in the GUI session | ✅ | ❌ (terminal/other app fronts) | Prohibited | Reachable citizen; activation needs §5.2's sequence; probe conditions (§6) |
| `open`/`launchd` GUI-domain job, never fronted | ✅ | ❌ | Prohibited (bare) / from plist (bundled) | Same as above |
| SSH / daemon / other user's session | ❌ | n/a | Prohibited | No WindowServer to activate in (§3) — silent AppKit degradation unless preflighted |

"Background" in the code (`LSBackgroundOnly`, policy `Prohibited`) is
a *process-type* statement; "background" in the user's shell is just
*not frontmost*. `tl` from a shell is the second, starts with the
first's policy, and must climb out via `setActivationPolicy:`.

### 5.2 The sequence that actually activates (measured)

From §6 probes (shell-launched, Firefox frontmost, generic
`runUntilDate:` pumping, **no `[NSApp run]`**):

1. `setActivationPolicy:Regular` → `YES`, policy 0 — necessary for
   bare `tl`, and **not sufficient**: still inactive, frontmost
   unchanged, no Dock relevance until a tile-worthy app exists.
2. `activateIgnoringOtherApps:YES` with **no window yet** → **no
   effect** (frontmost unchanged after 0.5 s in probe 2 and after a
   longer 2 s wait in a repeat probe). `-activate` (14+) and
   `unhide:` likewise no-ops pre-window. `activateIgnoringOtherApps:NO`
   also no-op (as documented: another app *is* active).
3. Create + `makeKeyAndOrderFront:` a window → window becomes visible
   for the (still inactive) background app; frontmost **still**
   unchanged. Visibility ≠ activation.
4. `activateIgnoringOtherApps:YES` **now** → frontmost switches to
   the probe process (bare: `frontName=tl2`; bundled: `TlProbe`) —
   but `[app isActive]` **still reads `NO`** 0.5 s later and
   `NSApplicationDidBecomeActiveNotification` has not fired, because
   AppKit's cached active flag is updated by its own event dispatch
   (`[NSApp run]`/`nextEvent…` machinery), not by a generic runloop
   pump. `deactivate` likewise showed no immediate frontmost change
   within 0.2 s.
5. Bundled-vs-bare changed **identity and initial policy only** —
   steps 2–4 replicated identically. Launching via `open` (frontmost
   from birth, Regular process type) is the unmeasured third context;
   do not extrapolate probe numbers to it.

Rules for any `tl` design distilled from this:

- **Order: policy → window shown → activate → (event loop).** Guests
  that activate before showing anything (a common `applicationDidFinishLaunching:`
  pattern *after* window setup) are fine natively; guests that
  activate bare, early, and poll `isActive` will spin under `tl`'s
  pumping regime even though WindowServer frontmost already switched.
- **Verify activation out-of-band:** poll
  `[[NSWorkspace sharedWorkspace] frontmostApplication].processIdentifier
  == getpid()` (the probe's reliable signal), not `isActive` alone;
  and expect `void` APIs to need the app's event loop actually
  running for notifications to land.
- **Frontmost is the user's moving target:** in one repeat probe the
  user clicked another app mid-run and `frontmostApplication` changed
  with no `tl` involvement. Tests must own the session (fresh login,
  no human) or assert PID-relative deltas, never absolute front apps.

### 5.3 The `tl`-specific threading/runloop wall

Even where the trio "works" natively, inside `tl` there are two
structural problems no selector shim removes:

- **Main thread:** `tl`'s main thread runs the interpreter loop;
  guest worker threads are host pthreads. An AppKit call intercepted
  on a guest thread arrives on a non-main host thread. Bridging must
  bounce to the main thread (`dispatch_async(dispatch_get_main_queue())`
  / runloop perform) — but the main thread is interpreting the guest
  `main` that is blocked waiting for the call's return. Deadlock
  unless the interpreter periodically pumps a host queue (a designed
  yield point, e.g. at host-call boundaries) or guest execution moves
  off the main thread entirely (owning engineering change).
- **Event loop:** `[NSApp run]` (or `NSApplicationMain`, if a guest
  calls it) entered from inside a marshalled host call would spin the
  host loop with the interpreter call stack suspended beneath it;
  guest delegate/data-source callbacks then re-enter the interpreter
  mid-`objc_msgSend`. `runUntilDate:` pumping (what the probes did)
  keeps `isActive`/activation notifications stale (§5.2 step 4).
  Either the host loop owns the thread and guest code is resumed
  message-by-message (proxy/IPC design, `agents/17` §6.3), or there is
  no real `NSApp run` at all (headless stub, §7.2). There is no
  third, accidental option.

---

## 6. Empirical probes (this machine, reproducible shape)

Environment: macOS 15.8.5 (24H350), x86_64 host (the `tl` target
machine class), Aqua session `gui/501`, Firefox frontmost at start.
Throwaway x86_64 probes compiled `-framework AppKit`, **named `tl` /
`tl2` / `tl4` deliberately** — process/Dock identity follows the
executable basename (§4), so a probe named anything else would not
measure `tl`'s identity. No probe was kept in the tree; shape:

```objc
NSApplication *app = [NSApplication sharedApplication];
printf("policy=%ld active=%d curBundle=%s curName=%s front=%s\n", …);
BOOL ok = [app setActivationPolicy:NSApplicationActivationPolicyRegular];
[app activateIgnoringOtherApps:YES];
[[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.5]];
/* poll [NSWorkspace sharedWorkspace] frontmostApplication, [app isActive] */
```

**Probe A (bare `tl`, no window):**

| Step | Result |
|---|---|
| `sharedApplication` | non-nil, `class=NSApplication`, `NSApp` identical, main thread |
| initial | `policy=2`, `active=0`, `curBundle=(null)`, `curName=tl`, `mainBundlePath=<exe dir>`, `icon` non-nil 128×128/1 rep, `dockTile` object exists (object ≠ shown tile) |
| `setActivationPolicy:Regular` | `1`, `policy=0` |
| `activateIgnoringOtherApps:NO` (+0.3 s pump) | frontmost still Firefox, `active=0` |
| `activateIgnoringOtherApps:YES` (+0.5 s pump) | **unchanged** — still Firefox, `active=0` |

**Probe B (adds a window; bare `tl2` and bundled `TlProbe.app` exec, identical pattern):**
window created unshown → `YES`/`-activate`/`unhide:` all no-ops →
`makeKeyAndOrderFront:` shows window, frontmost still Firefox →
`activateIgnoringOtherApps:YES` → frontmost switches to probe PID
(name `tl2` bare / `TlProbe` bundled) while `isActive` remains `0`
and no `DidBecomeActive` fires within the pump window → `deactivate`
→ no immediate change observed.

**Probe C (policy return semantics, bare `tl4`):**

| Call | Returns | Policy after |
|---|---|---|
| initial | — | 2 |
| `set(Accessory)` | 1 | 1 |
| `set(Accessory)` again | **0** | 1 |
| `set(Prohibited)` | 1 | 2 |
| `set((NSApplicationActivationPolicy)99)` | **0** | 2 (unchanged) |
| `set(Regular)` | 1 | 0 |
| `set(Regular)` again | **0** | 0 |

**Probe D (bundled direct exec, no `open`):** same binary in a minimal
`.app` (`CFBundleIdentifier`/`CFBundleName` set, no `LSUIElement`, no
icon file): initial `policy=0`, `curBundle=org.example.tlprobe`,
`curName=TlProbe`, `processName=tl` still; `set(Regular)` returns `0`
(already Regular — Probe C's rule); activation steps identical to
Probe B. Direct exec still finds the bundle via executable path —
consistent with `25-infoplist-keys.md` §2 — while skipping
LaunchServices registration/`open` frontmost launch.

Caveats: single machine/session/OS; human focus changes can
move `frontmostApplication` under the probe (observed once); probes
pumped a generic runloop and never entered `[NSApp run]`, which is
itself one of the findings (§5.2 step 4, §5.3). Re-run Probe A–D
shapes on any future wrapper build before trusting §5 numbers there.

---

## 7. What `tl` should do with these three selectors

### 7.1 v1 (now): loud reject, and close the lazy-load hazard

Per `agents/17-frameworks-gui.md` §1.2, an AppKit-linked guest fails
at load with a named diagnostic. Concretely for this trio: if the
guest load graph names `AppKit.framework` (or imports
`_OBJC_CLASS_$_NSApplication` / `NSApplicationMain`), exit 126 with
`tl-run: AppKit guest unsupported (NSApplication unavailable in tl-cli mode)`
**before** `resolve_symbol()` lazily `dlopen`s host AppKit (§2). A
guest `sharedApplication` answered by today's `host_stub` returning
`0` (silent `nil` app, all later messages no-opping) is the worst
outcome: it converts a scope decision into a hang. Fail fast.

### 7.2 v2 (headless stub): record, don't activate

If/when guest-side ObjC stubbing lands (`agents/17` §6.2 item 4),
implement `NSApplication` as a **guest-runtime stub class**; the trio:

| Selector | Stub semantics | Divergence from native (document in code) |
|---|---|---|
| `+sharedApplication` | Return the single translator-owned stub instance (guest object); `NSApp` global in guest shim | No host `NSApp` exists; `isRunning`/`run` (§7.2 note) must be defined by the stub layer, not borrowed from AppKit |
| `-[stub setActivationPolicy:]` | Validate 0/1/2; store; return `YES` iff value changed (mirroring Probe C), `NO` for same/invalid | No Dock/menu effect — there is no host app to show |
| `-[stub activateIgnoringOtherApps:]` | Log (`TL_TRACE_IMPORTS`-style: `stub: activateIgnoringOtherApps:YES ignored (headless)`); no-op | Never touches WindowServer; guests polling `isActive` must see stub-defined state (recommend: activation recorded, `isActive` answers from stub state so logic tests progress, with the divergence logged once) |

The stub must never `dlopen` AppKit "just for these three" — scalar
marshalability is not the barrier (§7.3); identity, main-thread, and
runloop ownership are.

### 7.3 Wrapper/broker (native host app): proxy by handle, honestly labelled

If a `TranslationLayer.app`-style native wrapper ships (Regular,
`open`-launched, frontmost — the `26-menubar.md` precondition), real
host AppKit calls become legitimate **in wrapper code**, and guest
calls to the trio are proxied:

- **Identity:** `sharedApplication` creates the wrapper's real
  `NSApp` once, on the wrapper main thread, before its runloop.
  Guest-visible `id` is a **proxy handle** (table entry → retained
  host `NSApplication`), never a raw host pointer stored in guest
  memory and never a guest pointer handed to AppKit. All three
  selectors marshal trivially once the handle exists: enum/`BOOL`
  are single integers; `setActivationPolicy:`'s `BOOL` return maps
  directly (preserve Probe C semantics for free by calling the real
  thing).
- **`activateIgnoringOtherApps:`:** map guest old-selector → host
  old-selector for behavioural fidelity on current OSes, logging the
  deprecation; or → `-activate` if/when the wrapper's minimum OS
  makes cooperative semantics acceptable — pick one, document the
  semantic delta (§1.3), never both silently. Remember §5.2: even
  host-side, the call needs a shown window and a running event loop
  to mean anything; an `open`-launched wrapper is usually already
  frontmost, making guest activation calls harmless no-ops rather
  than the main event.
- **Policy seeding:** read guest `LSUIElement`/`LSBackgroundOnly`
  from the guest plist as *data*; apply to the **host** app only by
  explicit wrapper policy (log `guest LSUIElement=1 → host policy
  Accessory`). Default: wrapper's own plist wins.
- **The delegate wall (out of trio scope, in trio's blast radius):**
  the first `setDelegate:` with a guest object breaks naive bridging
  (§5.3, `agents/17` §3.2). The trio working in isolation must never
  be cited as "AppKit bridging works."
- **Forbidden:** `CPS*`/`TransformProcessType` private process-type
  surgery, `SLPS*` activation calls bypassing AppKit, spoofed
  bundle IDs/icons presented to LS/WindowServer/TCC. Public
  `setActivationPolicy:` + `-activate` are the whole toolkit.

---

## 8. Failure modes (symptom → cause)

| Symptom | Cause (this doc) |
|---|---|
| Dock/Cmd-Tab shows `tl-run` (or `tl`) running the guest | Host identity (§4) — expected under every design; only a bundled wrapper changes the label, to the wrapper's |
| No Dock icon / no menu bar despite guest expecting `Regular` | Bare `tl` starts `Prohibited`; nothing called `setActivationPolicy:Regular` (§1.2, §4) |
| `setActivationPolicy:Regular` returns `NO` "failure" | Already `Regular` (Probe C/D) — check `activationPolicy`, not the `BOOL` alone |
| Window visible but never takes keyboard focus | Ordered front while app inactive; activation call came before the window existed or no event loop ran (§5.2) |
| `activateIgnoringOtherApps:YES` "does nothing" | No window shown yet, or no Aqua session, or called from a non-main thread (§5.2, §3, §5.3) |
| Guest polls `isActive`, loops forever, though app is frontmost | Generic runloop pump without AppKit event dispatch; `isActive` lags `frontmostApplication` (§5.2 step 4) |
| Crash inside AppKit after `sharedApplication` "worked" | Delegate (or any guest class instance) handed to host runtime — split-brain `isa` (§7.3, `agents/17` §3.2) |
| Silent hang, guest thinks `NSApp` is `nil` | Unresolved import → `host_stub` 0 (§2) — must become loud reject (§7.1) |
| TCC prompts / Settings entries name `tl`, X rebuilds invalidate grants | No bundle ID, ad-hoc cdhash DR (`33-tcc.md` §1) — wrapper bundle fixes stability, not guest attribution |

---

## 9. Tests (minimum)

Native-host probes (repeat §6 shapes as fixtures):

- [ ] Bare copy named `tl-run`: initial policy `2`, `bundleIdentifier`
      `nil`, `localizedName == "tl-run"`; `set(Regular)` → `YES`/0;
      repeat `set(Regular)` → `NO`/0; `set(99)` → `NO`, unchanged.
- [ ] Same binary direct-exec'd inside a minimal `.app` (no
      `LSUIElement`): initial policy `0`, bundle ID/name from plist,
      `processName` still the executable basename.
- [ ] Shell-launched in a quiet Aqua session: `activateIgnoring…:YES`
      pre-window = frontmost unchanged (≥2 s); post-`makeKeyAndOrderFront:`
      = frontmost PID switches; assert on `frontmostApplication`,
      record `isActive` separately (expected lag without `[NSApp run]`).
- [ ] No-session negative (SSH/daemon context where available):
      preflight (§3) refuses brokered GUI with the one-line diagnostic;
      headless stub (§7.2) still serves the trio without host AppKit.

Guest-side (once a stub/proxy exists):

- [ ] `sharedApplication` twice → identical handle; `NSApp` consistent.
- [ ] Policy sequence `Regular→Regular→99→Accessory` returns
      `YES, NO, NO, YES` under both stub (§7.2) and proxy (§7.3).
- [ ] `activateIgnoringOtherApps:` YES and NO both logged, never
      crash, never load host AppKit in stub mode (assert AppKit not
      in loaded images).
- [ ] AppKit-linked fixture under v1 `tl` → exit 126, named-framework
      diagnostic, no guest code executed (§7.1).

---

## References

- macOS SDK headers in `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk`:
  `AppKit.framework/Headers/NSApplication.h` (`sharedApplication`,
  `setActivationPolicy:`, `activateIgnoringOtherApps:` deprecation
  note, `-activate` cooperative contract),
  `AppKit.framework/Headers/NSRunningApplication.h`
  (`NSApplicationActivationPolicy` values and the
  unbundled-executable `Prohibited` default comment).
- Apple Developer Documentation — `NSApplication`,
  `NSApplicationActivationPolicy`, `NSRunningApplication`
  (activation, Dock presence, and cooperative-activation semantics).
- Companion specs: `agents/17-frameworks-gui.md` (GUI scope, split-brain
  runtime, WindowServer citizenship), `agents-app/25-infoplist-keys.md`
  (`LSUIElement`/`CFBundleIconFile` and bundle identity),
  `agents-app/26-menubar.md` (Regular-policy precondition for the menu
  bar), `agents-app/33-tcc.md` (host-process identity/TCC attribution),
  `agents-app/03-bundle-paths.md` (how `tl-run` resolves a guest `.app`
  without LaunchServices).
