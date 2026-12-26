# 34 — LaunchServices Routing: Making `open SomeArm64.app` Go Through `tl`

> **Owner:** Agent 34/50 (app/LaunchServices series). **Scope:** how an arm64-only
> `.app` bundle gets *delivered to* `tl` instead of dying at the kernel's
> `execve` — via a `tl-open` terminal wrapper and via a Finder-visible shim
> bundle, `TlLauncher.app`. **Non-goals:** making the guest GUI-capable (that is
> Agent 17 — AppKit/UIKit/Metal guests are rejected by `tl` today, and this
> document does not change that), Mach-O loading/interpreter details (Agents
> 01–09), or signing policy (Agent 14). Exit-code and CLI contracts referenced
> here are Agent 13's; the `.app` packaging baseline is Agent 20 §9.2–9.3.

---

## Verdict up front

1. **There is no LaunchServices API — and no Info.plist key — to redirect the
   execution of a given bundle through a translator.** LS launch resolution is,
   by construction, "find the bundle, exec its `CFBundleExecutable`." Handler
   registration (`CFBundleURLTypes`, `CFBundleDocumentTypes`, the user-defaults
   `LSHandlers` table) selects a default app for *documents and URLs by
   scheme/UTI*; it never selects an *executor for a bundle id*. `-b <id>` and
   `-a <name>` look a bundle *up by id*; they do not repoint that id's exec.
2. **System apps therefore cannot be hijacked, and third-party signed apps
   cannot be hijacked without modifying and re-signing the bundle** — which for
   `/System` volumes also means defeating SIP/the sealed system volume and
   breaking the code signature, entitlements, and any hardened-runtime
   identity, i.e. it is not a supported operation at all.
3. **Two routings are supportable, and neither intercepts a double-click on the
   original icon:**
   - `tl-open` — a terminal script used *instead of* `open(1)`. Ship this first;
     it alone preserves stdio and Agent-13 exit codes exactly.
   - `TlLauncher.app` — an `LSUIElement` helper bundle whose executable *is*
     `tl` (a copy, with an argv0-dispatched launcher mode). It receives bundle
     paths by drag-and-drop onto its icon, `open -a TlLauncher`, and Open
     With — never by double-clicking the target app.
4. **The only way a double-click on the original icon lands in `tl` is a
   per-target shim inside that bundle** (replace `Contents/MacOS/<exe>` with a
   forwarder to the renamed real binary, re-sign). It works but breaks the
   signature/entitlements and is overwritten by app updates. Opt-in tool
   (`tl-wrap`), never the default install.
5. **Routing ≠ translation.** Today this machinery delivers an arm64 CLI guest
   packaged as a `.app` to `tl` correctly, and delivers a real AppKit `.app` to
   a loud, named rejection (Agent 17 §1.2). Any document or README text that
   implies `open SomeArm64.app` will show windows after this lands is wrong.

Verified host facts used below: `tl` currently dispatches purely on argv0
(`tl-run`/`tl-info`/`tl-list-imports`), falling back to run mode for any other
argv0 with `argc > 1` (`src/tl.c` `main`), and takes a Mach-O *file* path — it
knows nothing about bundles, `Info.plist`, or Apple Events. Dev host is Intel
x86_64, macOS 15.8.5 (Agents 18/20).

---

## 1. How LaunchServices actually decides — and where `tl` is never called

### 1.1 The four `open(1)` shapes (man `open`, macOS 15)

| Invocation | LS resolution |
|---|---|
| `open /path/To/Some.app` | The bundle **at that path**; exec = its `CFBundleExecutable` |
| `open -a Name` / `-a /path/App.app` | Search installed bundles by name/path; for documents, the named app gets the file-open Apple Event |
| `open -b com.example.App` | `NSWorkspace URLsForApplicationsWithBundleIdentifier:` — per-bundle-id lookup of the app *itself* |
| `open <file-or-URL>` (no `-a`) | Default handler for the file's content type / the URL's scheme (`LSHandlers` user defaults) |

Finder double-click on a `.app` is case 1: LS opens that bundle and spawns
`Contents/MacOS/<CFBundleExecutable>` with `argv[0]` = the exec path, plus any
`--args` tail (terminal only). Stdio is not a terminal, the environment is the
session environment ("Opened applications inherit environment variables just as
if you had launched the application directly through its full path" — `open(1)`),
and documents arrive afterwards as `kAEOpenDocuments` Apple Events — for an app
launch there are no documents.

### 1.2 Today's failure on Intel

For an arm64-only bundle, that spawn fails in the kernel (`bad CPU type`):
the exec has no x86_64 slice, `tl` is never invoked, and the user gets the
Finder/`open` error. `tl`'s whole job is to be the process that *would* have
been exec'd. Everything in this document is about legitimately becoming that
process — there is no LS setting for "exec this other binary instead," which is
the precise gap.

### 1.3 What registration can and cannot do

An app *registers* (by being installed in a searched location —
`/Applications`, `~/Applications`, `/System/Applications` — and being scraped
by LaunchServices, forceable with
`/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister -f <App.app>`):

- `CFBundleIdentifier` — its identity. **This is the per-bundle-id key:**
  lookups by `-b`/`-a` resolve to the bundle claiming that id.
- `CFBundleURLTypes` — URL schemes it claims (`tl://…`).
- `CFBundleDocumentTypes` + `LSItemContentTypes` + `LSHandlerRoleAll/Viewer/…`
  — content types/extensions it can open; LS then offers it in *Open With* and
  can make it the default handler for those types.
- `LSHandlerPreferredVersions` etc. — disambiguation among *multiple bundles
  claiming the same id*.

Modern API surface is `NSWorkspace`
(`URLForApplicationToOpenURL:`, `setDefaultApplicationAtURL:toOpenContentType:…`);
the `LSInfo.h` C calls (`LSCopyDefaultApplicationURLForURL`,
`LSSetDefaultApplicationForURL`, …) are deprecated since 10.10 in favour of
exactly those. None of them — old or new — express "when bundle `X` is
launched, run translator `Y` on `X`'s exec." The mapping LS maintains is
**handler-for-a-request-type → bundle**, and launching a bundle is not a
request-type lookup; it is identity resolution. There is likewise no
per-language "interpreter for Mach-O arch" registration comparable to
`binfmt_misc` on Linux. This is a structural absence, not a missing flag.

Consequences, each load-bearing for the options below:

- **Registering TlLauncher as the default handler for the
  `com.apple.application-bundle` content type does not redirect double-clicks
  on `.app`s.** Double-click is case 1 above, not a content-type-open request.
  (It *would* make TlLauncher the app LS asks to open bundle-typed documents
  generally — pure downside: it appears in every app's Open With menu.)
- **A second bundle claiming the target's `CFBundleIdentifier` does not
  reliably shadow it.** Duplicate-id resolution (search order, registration
  recency, `LSHandlerPreferredVersions`) is a disambiguation heuristic between
  *copies of an app*, not a redirection mechanism; a shadow copy also has to be
  a valid, signed bundle to be scraped at all. Rejected (§6).
- **System apps (`com.apple.*` under `/System`) are doubly unreachable:**
  SIP/sealed-volume makes the bytes immutable, many system binaries live in
  the dyld shared cache with no file to replace, and even a replaced exec
  fails AMFI/library-validation under the original signature. Any design
  predicated on intercepting `open -b com.apple.Safari` is dead on arrival.
- **`DYLD_INSERT_LIBRARIES` into the target is not a workaround:**
  injection happens inside a process that first has to `execve` successfully
  (arm64-only doesn't, on Intel), and restricted/signed bundles strip dyld
  environment anyway. The translator must be the exec'd image, not a passenger.

---

## 2. Shared core: bundle resolution + arch decision (built once, used by both routes)

`tl-open` and TlLauncher must make identical decisions or they will drift.
Resolution lives in `tl` (single binary, existing fat-header parser), not in
shell:

```
tl app [--dry-run] <Bundle.app> [--] [guest-args...]
```

Contract:

1. **Resolve.** Canonicalise the path (`realpath`, strip trailing `/`).
   Require a directory containing `Contents/Info.plist`; the `.app` suffix is
   neither necessary nor sufficient. 127 if the path does not exist (Agent 13),
   126 if it exists but is not a bundle / has no parseable plist.
2. **Read the plist** with `CFPropertyList` (binary or XML; never shell out to
   `PlistBuddy` from the hot path, and never regex a plist — quoting/encoding
   of bundle paths with spaces and non-ASCII is exactly where shell breaks).
   `CFBundleExecutable` is required; fall back to the bundle basename with a
   stderr warning, matching LS's tolerance for older bundles. Capture
   `CFBundleIdentifier` for logging.
3. **Locate the exec** at `Contents/MacOS/<CFBundleExecutable>`; require a
   regular, executable file. Missing/not-executable → 126 (Agent 13: exists
   but unloadable). Resolve symlinks in the exec path so guest argv[0] is the
   real file LS would have spawned.
4. **Decide by slices** (read the fat header directly — `tl info` today prints
   only the *selected arm64* slice, so it cannot answer "is there an x86_64
   slice?"; a fat-aware listing is new code, however small):

   | Slices present | Decision | Why |
   |---|---|---|
   | `x86_64` (any mix) | `native` | Run natively; translating a runnable binary is pure loss and changes identity/stdio semantics |
   | `arm64`/`arm64e` only | `translate` | The case `tl` exists for (`arm64e` additionally requires PAC-strip mode, Agent 15) |
   | `i386` only, non-Mach-O, truncated | `reject` → 126 | Nothing `tl` can run |
   | unreadable exec header | `reject` → 126 | Same |

5. **`--dry-run`** prints one `key: value` per line (Agent 13 §3 style —
   `bundle:`, `bundle-id:`, `executable:`, `slices: x86_64 arm64`,
   `decision: native|translate|reject`) and exits 0 unless `reject`.
   `tl-open`/TlLauncher/tests consume *this*, never `lipo -info` string
   scraping. (Stopgap until it lands: `lipo -info` + `plutil -extract`
   in the shell script — acceptable for a v0 script, but it is precisely this
   duplication the `tl app` subcommand exists to delete.)
6. **GUI preflight is a warning line, not a second decision engine:**
   `--dry-run` also emits Agent 17's framework scan result
   (`guest: cli` / `guest: gui-unsupported (linked: AppKit)`), derived from the
   exec's `LC_LOAD_DYLIB` list (already printed by `tl info` as `library:`).
   `decision: translate` + `guest: gui-unsupported` still routes to `tl run`,
   which then fails loud with the named framework (Agent 17 §1.2). Do not
   pre-emptively refuse in the launcher — one rejection authority, in `tl`.

Guest argv[0] under `tl app` is the **absolute exec path** — what LS+native
spawn would pass — deliberately differing from Agent 13's "path as given" for
direct `tl-run <file>` use. Documented divergence, contained to bundle mode.

---

## 3. Option A — `tl-open`: the terminal route (ship first)

A `/bin/sh` script installed on `PATH` (`~/bin/tl-open` or the dist prefix;
`$TL_BIN` override, else `tl` found next to the script / in `PATH`). It is a
**filter over `open(1)`**, not a reimplementation of it:

### 3.1 Algorithm

1. Parse the supported subset (§3.2). Anything outside it → exit 2 with a
   `tl-open:` line naming the unsupported flag and the remedy (`/usr/bin/open`
   for pass-through cases, `open -a TlLauncher …` for Finder-style delivery).
   Never silently drop or mangle an argument — Agent 13's "unknown options are
   an error" rule applies to the wrapper too.
2. For each positional path that resolves (§2) to a bundle:
   - `native` decision → **delegate**: hand the *original argv verbatim* to
     `/usr/bin/open`. LS semantics (single-instance delivery, activation,
     document Apple Events to a running instance) are preserved exactly where
     they work.
   - `translate` decision → collect for step 3.
3. If nothing needed translation, `exec /usr/bin/open "$@"` — the wrapper
   disappears and behaviour is byte-identical to not having installed it.
4. If exactly one bundle needs translation (the overwhelmingly common case):
   `exec "$TL_BIN" app <bundle> <guest-args...>` with `--env`/stdio redirects
   applied. `exec`, not fork+wait, so guest signal death re-raises through
   `tl` itself and exit codes are Agent-13-exact (0–255 passthrough,
   124/126/127). The shell is gone; there is no wrapper to swallow a signal.
5. Mixed/multiple bundles: process in order (native ones via `open`, translated
   via `tl app` `fork`+`wait`), stop at the first non-zero exit and return it.
   Documented; multi-app `open` is rare and `-W` semantics for the native
   members are `open(1)`'s (exit 0 once opened — see divergence table).

### 3.2 `open(1)` subset

| Flag | `tl-open` behaviour |
|---|---|
| `<path.app>`, `--args …`, `-W`, `-n`, `--env K=V`, `--stdin/--stdout/--stderr PATH`, `--arch arm64\|x86_64\|any` | Supported: `--args` tail forwarded verbatim (incl. leading `-`, spaces via `"$@"`); `-W` accepted as no-op (`tl-open` *always* waits on the translated path); `-n` no-op (each launch is a new process anyway); `--arch` cross-checked against the slice decision, mismatch → 126 |
| `-g`, `-j`, `-F` (background/hidden/fresh GUI semantics) | Exit 2: meaningless for a terminal-attached translated guest; suggest `nohup tl-open … &` for fire-and-forget |
| `-a`, `-b`, `-e`, `-t`, `-f`, `-R`, `-u`, `-h`, `-s` | Exit 2 with hint. (`-a TlLauncher` is the supported spelling for this route — via real `open`, §4.) |
| Non-bundle paths / URLs | Pass through to `/usr/bin/open` untouched (§3.1 step 3) unless mixed with a translated bundle, in which case each is handled per-order |

### 3.3 Divergences from real `open` (state in `--help` and README, don't hide)

| Aspect | Real `open` on a GUI app | `tl-open` on a translated guest |
|---|---|---|
| Lifetime | Returns immediately; app is LS-spawned | Synchronous; shell blocked for guest lifetime (like `tl-run`) |
| Exit code | `open(1)`'s own (0 on successful open) | Guest's code / Agent-13 codes |
| Stdio | Detached (`/dev/null`-ish) | Inherited terminal unless `--stdout` etc. given — *required* for CLI guests, and `isatty()` answers will differ from a Finder launch |
| cwd | LS-defined; guests must not rely on it | Caller's cwd (CLI-guest expectation) |

### 3.4 What not to do

- **Do not shadow `/usr/bin/open`** (PATH tricks, a function named `open` in
  `~/.zshrc`): absolute-path callers, `sudo` env resets, `hash -r` staleness,
  and scripts doing `env -i open …` all bypass or break inconsistently, and
  silently changing every script's `open` is how a convenience becomes
  undebuggable. An *interactive-only* shell function is acceptable to document
  as a personal alias; the shipped artifact is named `tl-open`.
- **Do not parse `open -a <name>` app search in shell.** Name→bundle search
  (`/Applications`, `~/Applications`, Spotlight) is LS's job; TlLauncher's
  whole point (§4) is to be the `-a` target LS already knows how to find.

---

## 4. Option B — `TlLauncher.app`: the Finder-adjacent route (the shim `.app`)

### 4.1 What can deliver a bundle path to it — and what cannot

| Trigger | Reaches TlLauncher? |
|---|---|
| Drag target `.app` onto TlLauncher's Dock/Finder icon | **Yes** — Finder launches it (if needed) and sends `kAEOpenDocuments` with the dropped file URLs |
| Right-click target → *Open With → TlLauncher* | **Yes, if** TlLauncher declares the app-bundle content type (§4.2) — same Apple Event |
| `open -a TlLauncher /path/To/Some.app` | **Yes** — Apple Event (file argument) |
| `open -a TlLauncher --args /path/To/Some.app [guest-args…]` | **Yes** — argv (§4.3 argv mode) |
| `open -b <TlLauncher-id> --args /path/To/Some.app` | **Yes** — argv |
| **Double-click `Some.app`** | **No.** LS launches `Some.app`'s own exec (§1). This is the limitation §5 exists for |
| Double-click `TlLauncher.app` itself | Launches the helper with no paths → brief idle-listen then exit (§4.3); never a user-facing app |

### 4.2 Bundle layout and `Info.plist`

```
TlLauncher.app/                          (generated by `make launcher`; never hand-assembled)
└── Contents/
    ├── Info.plist
    ├── MacOS/
    │   └── TlLauncher                   # byte copy of x86_64 `tl` (§4.3) — not a symlink
    └── Resources/
        └── TlLauncher.icns
```

A symlink for `MacOS/TlLauncher` (dev convenience only) breaks bundle sealing:
`codesign --deep` seals the target, not the link, and a copied-out bundle is
dead. The make target copies the binary, renders the plist with the version
stamp (Agent 20 §9.2 pattern), and `codesign --force --deep -s -` ad-hoc;
Developer-ID/notarisation stay behind the same `TL_SIGN_ID` gate as Agent 20.

Plist keys (the load-bearing ones):

```xml
CFBundleIdentifier        org.translationlayer.TlLauncher   (placeholder; pick at packaging)
CFBundleExecutable        TlLauncher
CFBundleName              TlLauncher
LSUIElement               true        <!-- agent: no Dock icon, no menu bar; Force-Quittable -->
CFBundleDocumentTypes     [ { CFBundleTypeName: "macOS Application",
                              LSHandlerRoleAll: true,
                              LSItemContentTypes: [ com.apple.application-bundle ] } ]
NSMinimumSystemVersion    (host floor from Makefile, e.g. 13.0)
```

`LSUIElement` is what makes this a helper rather than an app a user "opens":
LaunchServices still launches it, spawns its exec, and delivers Apple Events,
but it claims no activation presence. Deliberately **omit** a `tl://` URL
scheme in v1: scheme content arrives percent-encoded, any installed app can
fire it with attacker-chosen paths and no user gesture (§4.5), and nothing
needs it — `-a … --args` and drag-drop cover the cases.

Claiming `com.apple.application-bundle` in `CFBundleDocumentTypes` is
intentionally noisy (TlLauncher appears in every `.app`'s Open With list) and
is the price of that list offering it. **Install must not set it as the
*default* handler for that type** — see §1.3 for why that buys nothing and
costs confusion.

### 4.3 Executable design: `MacOS/TlLauncher` *is* `tl`

The bundle's exec is a copy of the x86_64 `tl` binary. Consequences that must
be engineered, not discovered:

- **Dispatch.** `main` gains an exact-argv0 test (`TlLauncher`) *before* the
  existing substring cascade, because today `TlLauncher` matches nothing,
  falls into `argc > 1 → run mode`, and would try to load the bundle
  *directory* as a Mach-O. Two launcher modes, selected by argc:
  - **argv mode** (`argc ≥ 2`, reached via `open -a … --args`): `argv[1]` is
    the bundle path, the rest are guest args verbatim. Resolve per §2, then
    run. Diagnostics to stderr prefixed `TlLauncher:`; exit codes are
    Agent-13's (the child guest's, §4.4).
  - **AE mode** (`argc == 1`, reached via drop/Open With/`open -a <path>`):
    a plain C `main` receives *nothing* from Finder unless it installs an
    Apple Event handler and runs a run loop — argv is empty by design in this
    path. So AE mode installs handlers for
    `kCoreEventClass`/`kAEOpenDocuments` (extract the direct-object list of
    file URLs — `typeFSRef`/`typeApplicationURL`, never string-splitting;
    paths with spaces/Unicode are the norm) and `kAEQuitApplication`
    (clean exit), then runs `CFRunLoop`. Returning `noErr` happens **after
    spawning** (§4.4), so Finder never blocks on guest lifetime.
- **Link cost/gate.** AE mode needs CoreFoundation + CarbonCore
  (`AEInstallEventHandler`), which `tl` does not link today (`-ldl` only).
  Linking them into `tl` is small and inert for the other modes, and keeps one
  binary to sign/copy/stamp. **Decision gate at implementation time:** if
  maintainers refuse framework linkage in `tl.c`, the fallback is a ~200-line
  dedicated `tl-launcher` ObjC front-end as `MacOS/TlLauncher` that execs a
  sibling `Resources/bin/tl-run` — functionally identical, one more binary in
  the bundle. Either way the *contract* (argv/AE → §2 resolution → spawn) is
  this section's; only the exec file's provenance differs.
- **Bare double-click / idle.** AE mode with no queued event (user double-clicked
  TlLauncher itself) services already-queued events briefly, then logs
  `TlLauncher: no bundle given — drop an .app on TlLauncher or use open -a`
  and exits 0. It must not linger invisibly: an `LSUIElement` process with no
  Dock icon that never exits reads as a hang. A later drop simply relaunches it.
- **Logging.** In AE/Finder context stderr is not a terminal (it is whatever
  launchd gave the process — effectively `/dev/null` for the user). All AE-mode
  diagnostics go to `~/Library/Logs/TlLauncher.log` (append) *and* `os_log`;
  argv mode logs to stderr, `TlLauncher:`-prefixed, stdout kept pure (Agent 13
  §6 applies in both modes — guest output, if any, is never added to).

### 4.4 Forwarding: from received path to running guest

For each received path, in order:

1. Resolve per §2 against the *absolute, canonical* bundle path.
2. `reject` → log the named reason, continue with the next path; argv mode
   returns 126. `native` decision → **`posix_spawn` the bundle's exec
   directly** (`argv[0]` = exec path, guest args appended, environment
   inherited, cwd = caller's in argv mode / `$HOME` in AE mode). **Never**
   delegate via `/usr/bin/open` or `LSOpenApplication` here: TlLauncher must
   not ask LS to open a bundle it might itself be the handler for (the loop is
   one mis-registered default away), and direct spawn surfaces spawn failure
   as a real 126 instead of an LS error the user never sees. Accepted cost,
   documented: no LS single-instance semantics — dropping an already-running
   x86_64 app spawns a second instance where native `open` would Apple-Event
   the first. For the translated case there is no running instance to deliver
   to anyway.
3. `translate` decision → **`fork` + `exec` a copy of `tl` in run mode**
   (`argv[0] = "tl-run"` so existing dispatch selects run mode with
   `argv[1]` = resolved exec path, guest argv[0] = that path — LS-shaped).
   Fork+exec-self (rather than in-process `run_mode`) keeps a crashing guest
   from killing the agent loop and lets AE mode run several drops
   concurrently. Set `TL_LAUNCHER_ACTIVE=1` in the child's environment:
   if the resolved exec *is* TlLauncher itself (self-drop), the §2 decision
   sees the marker and rejects 126 instead of recursing. In argv mode the
   parent `waitpid`s and mirrors the outcome exactly (guest exit code, or
   re-raise the guest's signal on TlLauncher itself — Agent 13 §5); in AE mode
   children are detached (`setsid`, `SIGCHLD` reaped via `SA_NOCLDWAIT`),
   stdio redirected to the log, parent returns from the event handler
   immediately and keeps listening until quit/idle-exit.
4. Multiple paths in one drop: spawn one child per `translate`/`native`
   path, log each line separately. Order observable only in the log in AE mode.

Environment policy: inherit the session environment as LS does for native apps
(`open(1)` semantics), with only `TL_LAUNCHER_ACTIVE` managed by the launcher.
`TL_TRACE*`/`TL_MAX_STEPS` pass through to the child `tl` per Agent 13.

### 4.5 Registration, install, security posture

- Install to `~/Applications/TlLauncher.app` (no admin), register with
  `lsregister -f`, verify with `open -a TlLauncher --args <fixture>.app`.
  Uninstall = unregister + delete; the LS database entry is derived state.
- **Trust model, stated plainly:** any local app can send TlLauncher an
  open-documents event naming an arbitrary `.app`, and the result is
  unsandboxed translated code execution as the user — the same trust as typing
  `tl-run` oneself, but with a broader trigger surface. v1 mitigations, all
  cheap: only accept paths that resolve (§2) to a real bundle with a regular
  executable; refuse to *translate* `com.apple.*` bundles (a system bundle
  should resolve `native` on this host anyway; an arm64-only `com.apple.*`
  hit means something is off — log and reject); log every launch with bundle
  id + exec path + decision. No URL scheme (§4.2) keeps an unauthenticated
  remote-ish trigger out of v1.
- **Quarantine:** a natively-launched app gets a Gatekeeper/`syspolicyd`
  assessment; a translated guest never kernel-execs, so no assessment ever
  sees it (cf. README safety note — `tl` maps the file itself and the guest
  signature is never kernel-evaluated). v1 policy: if `com.apple.quarantine`
  is present on the bundle, log a warning line (both modes) but proceed —
  the user's explicit `open -a`/`tl-open`/drop *is* the gesture. Any stronger
  policy (prompt-before-first-translate) is Agent 14's call, flagged here as
  the seam.
- Finder-launched guests get no terminal and a meaningless cwd; a CLI guest
  that wants a TTY or relative paths should be launched via `tl-open` (§3),
  and TlLauncher's AE mode should say so in its log line once per launch kind.

---

## 5. Option C — per-target shim (`tl-wrap`): the only true double-click

For one specific bundle, replace its exec in place:

1. `mv Contents/MacOS/<exe> Contents/MacOS/<exe>.tl-real` (backup, never delete).
2. Install at `Contents/MacOS/<exe>` a native shim (small x86_64 binary, or
   `#!/bin/sh` script — the kernel happily execs `#!` interpreters; a compiled
   shim avoids `$0`-resolution fragility): resolve its own directory
   canonically, `exec tl run <dir>/<exe>.tl-real "$@"` with argv[0] preserved.
3. `codesign --force --deep -s - <App.app>`, `lsregister -f <App.app>`.

Now Finder double-click, `open`, and `-b` all land in `tl` for that app, with
the original icon, name, and bundle id. Costs, all real:

- **Signature/entitlements destroyed** (either re-signed ad-hoc — losing
  sandbox container, hardened-runtime flags, keychain/TCC attribution to the
  original signer — or left broken, in which case AMFI kills it). The process
  presents *the shim's/tl's* identity to WindowServer/TCC, never the app's
  (Agent 17 §5 — never impersonate).
- **App updates overwrite the shim**, silently reverting to the failing native
  exec. `tl-wrap` must stamp a marker (`Contents/Resources/.tl-wrapped` with
  target version) and `tl-unwrap` must restore `<exe>.tl-real` byte-exact.
- **Nested helpers are not wrapped by wrapping the main exec:** `Contents/Helpers`,
  XPC services, login items, and `SMAppService` helpers are separate arm64
  Mach-Os LS/launchd will spawn natively and fail on. Each needs its own shim
  (recursively), and privileged helpers cannot be shimmed this way at all.
- **Never for system bundles** (§1.3).

Variant worth one paragraph: a **per-target TlLauncher proxy** — a copy of
TlLauncher.app renamed/re-iconed per app, with a private plist key
`TLTargetBundlePath` that its launcher mode reads when launched bare. Original
bundle untouched, signing stays the proxy's own, double-click works — on the
*proxy's* icon, which sits next to the original's and invites launching the
wrong one. Offer only if `tl-wrap`'s in-place mutation is unacceptable for a
specific app; do not build both by default.

---

## 6. Rejected approaches

| Idea | Why not |
|---|---|
| Set TlLauncher as default handler for `com.apple.application-bundle` to catch double-clicks | §1.3: bundle launch is identity resolution, not content-type handler lookup. Buys Open-With noise, catches nothing |
| Shadow bundle with the target's `CFBundleIdentifier` earlier in the search path | Duplicate-id resolution is heuristic, not contractual; requires a valid signed bundle; breaks `-b` lookups unpredictably |
| Edit `~/Library/Preferences/com.apple.LaunchServices/com.apple.launchservices.secure.plist` (`LSHandlers`) by hand | Same §1.3 limit (handlers key on scheme/type, not target-exec), and LS treats the file as its own cache — rebuilds/races are undocumented behaviour to depend on |
| Replace `/usr/bin/open`, wrap `lsregister`, DYLD-inject into Finder/LS | SIP-protected system binaries; also irrelevant — `open` already does the right lookup, the exec itself is the problem |
| `arch -arm64 …` / `--arch arm64` on real `open` | `open --arch` selects a slice that exists in the exec; it cannot conjure translation for a slice the host kernel won't run |
| Register a `tl://` URL scheme as the primary delivery | Percent-encoding, no-gesture trigger surface (§4.5), and `open tl://…` is strictly more awkward than `-a TlLauncher --args` |

## 7. Comparison and recommended sequence

| | `tl-open` (§3) | TlLauncher.app (§4) | `tl-wrap` (§5) |
|---|---|---|---|
| Double-click original icon | ✗ | ✗ | **✓ (only one)** |
| Terminal stdio + exit codes | **exact** | exact in argv mode; log-only in AE mode | guest-dependent (detached, like native) |
| Finder-native gesture (drop / Open With) | ✗ | **✓** | n/a (transparent) |
| Touches target bundle / signature | no | no | **yes — re-sign required** |
| Survives target updates | yes | yes | no (marker + re-wrap) |
| System apps | ✗ (§1.3) | ✗ (§1.3) | ✗ (§1.3) |
| New code needed | shell + `tl app` resolver | resolver + launcher mode (AE) + bundle build | shim + wrap/unwrap tooling |

Sequence:

- **P0 — `tl app` resolver (§2) + `tl-open` (§3).** Ships the terminal route;
  every later option reuses the resolver. Acceptance uses a CLI guest dressed
  as a bundle (§8) — real GUI apps correctly routing-then-rejecting is the
  expected behaviour until Agent 17's roadmap changes it.
- **P1 — TlLauncher argv mode.** Nearly free once `tl app` exists (dispatch +
  fork/exec + logging); covers `open -a TlLauncher --args …` immediately.
- **P2 — TlLauncher AE mode.** Carbon handler + idle-lifecycle + drag/drop;
  polish and the §4.3 link decision gate live here.
- **P3 — `tl-wrap` (opt-in experiment).** Only on demonstrated demand for
  icon fidelity, with backup/marker/unwrap built in from day one.

Packaging lands with Agent 20's `make dist`/`make app` discipline: `tl-open`
and `TlLauncher.app` are generated artifacts (copied `tl`, rendered plist,
ad-hoc sign), version-stamped so a stale bundle copy is detectable against the
CLI `tl` (`TlLauncher --version` vs `tl-run --version`).

## 8. Acceptance tests (all against a fake-CLI `.app` fixture)

Fixture: `tests-src/` CLI guest (e.g. `hello`) packaged as
`Fixture.app/Contents/{Info.plist,MacOS/hello}` with its real
`CFBundleExecutable`, no GUI imports — the only `.app` shape `tl` can execute
today. Plus a universal (x86_64+arm64) twin and a `com.apple.*`-id twin.

1. `tl-open Fixture.app` → guest stdout byte-exact, exit = guest's (incl. a
   non-zero-exit fixture); `TL_MAX_STEPS=…` → 124.
2. `tl-open Universal.app` → delegates to `/usr/bin/open` (assert via marker
   side-effect + no `tl` process); `tl-open Notes.txt` → untouched pass-through.
3. `tl-open Missing.app` → 127; bundle without exec / with truncated exec →
   126; unknown flag (`-a Foo`) → 2, nothing executed.
4. `tl-open Fixture.app --args -x "two words"` → guest sees both args verbatim.
5. `open -a TlLauncher --args Fixture.app` → runs; argv-mode exit code = guest's.
6. `open -a TlLauncher Fixture.app` (AE path) → guest runs detached, log line
   names bundle id, exec, `decision: translate`; double-clicking `Fixture.app`
   in Finder still does **not** invoke `tl` (assert the limitation, don't
   discover it in the field).
7. TlLauncher dropped on itself / on a `com.apple.*` fixture → 126 logged, no
   recursion, no second TlLauncher process.
8. `tl app --dry-run` on all fixtures → §2 decision lines exact; native twin
   reports `decision: native` and is never translated.
9. Real AppKit fixture → `tl-open RealGui.app` routes, then `tl` rejects with
   the linked-framework diagnostic (Agent 17 §1.2), exit 126, no window, no hang.
10. Bare Finder launch of `TlLauncher.app` → exits 0 within the idle grace,
    log line present, no lingering process (`lsappinfo` clean).

## 9. Risks and open questions

- **`CFBundle` identity for the guest.** A translated guest that later gains
  resource/bundle queries will see *TlLauncher's* (or no) main bundle, not the
  target's. §2's resolver knows the right bundle; surfacing it to a future
  guest-runtime emulation (e.g. a `TL_BUNDLE_PATH` the guest-runtime agent
  owns — noting Agent 13 currently strips `TL_*` from the guest env) is a
  deliberate follow-up, not something to hack in via environment here.
- **AE delivery variance.** `kAEOpenDocuments` direct-object types
  (FSRef vs URL vs alias) and delivery-to-just-launched-`LSUIElement` timing
  differ subtly across macOS versions; P2 needs tests on the pinned dev host
  (15.8.5) and the idle-grace value (§4.3) validated, not guessed.
- **Running-instance semantics.** Direct `posix_spawn` for `native` (§4.4)
  forfeits LS singleton/AE delivery; if TlLauncher ever becomes a *default*
  handler for something, that cost becomes user-visible. Keep it non-default.
- **`LSUIElement` + quarantine/Gatekeeper on the bundle itself:** the ad-hoc
  signed copy triggers the usual first-launch friction for redistributed
  builds (Agent 20 §9.3) — document right-click-open / `xattr -d
  com.apple.quarantine` for the *bundle*, separately from guest quarantine (§4.5).
- **Open:** should `tl-open`'s mixed-bundle mode (§3.1 step 5) continue past a
  failure instead of stopping? (Default above: stop, first non-zero wins.)
  Should TlLauncher AE mode queue drops received while a translated CLI guest
  occupies the foreground, or spawn concurrently (§4.4 currently: concurrent)?
  Both are one-line policy changes once a real user complains; neither blocks P0/P1.
