# 32 — Entitlements for the HOST process `tl`: JIT (none), AppKit, Accessibility/Automation

Agent 32/50 · TranslationLayer app-support series
Scope: **code-signing entitlements** (`codesign --entitlements`, Hardened
Runtime exceptions, App Sandbox keys) for the **host** `tl` process — what is
needed, what is useless, and what must never be granted — to (a) JIT, (b) load
AppKit, and (c) use Accessibility/Automation for screenshot verification.
TCC identity mechanics for the bare binary are Agent 33's subject; guest-side
entitlements are Agent 14 §6.1's (kernel-ignored, because the guest is never
`execve`d). This note assumes no code change beyond signing/packaging except
where flagged.

## 0. TL;DR

| Capability | Entitlement needed by HOST `tl`? | What actually gates it |
|---|---|---|
| **JIT** | **None.** `tl` is a pure AArch64 interpreter; it generates no executable pages | Nothing. (Future JIT only: `com.apple.security.cs.allow-jit` + `MAP_JIT` — §2.2) |
| **Load AppKit (host, native x86_64)** | **None.** AppKit is an Apple-signed platform framework | Library Validation passes by default under Hardened Runtime; wrong-arch/session/bundle issues are not entitlement issues (§3.1) |
| **Load AppKit (guest, arm64)** | **None helps.** No entitlement grants a cross-arch ObjC runtime | Architecture: host x86_64 AppKit cannot be called from interpreted arm64 guest code; a native broker process owning AppKit objects is the only route (§3.2) |
| **Accessibility** (AX tree, synthetic events) | **None exists.** There is no accessibility entitlement key | TCC Accessibility grant to the responsible process (`AXIsProcessTrustedWithOptions(..., prompt)`, `CGRequestPostEventAccess`); must be **unsandboxed** (§4.1, §5) |
| **Automation** (Apple Events to other apps) | **One:** `com.apple.security.automation.apple-events` `<true/>` — only because Hardened Runtime blocks the prompt without it | `NSAppleEventsUsageDescription` in `Info.plist` + per-target-app TCC Automation grant (§4.2) |
| **Screenshot** (ScreenCaptureKit / window capture) | **None exists** for ordinary capture (enterprise persistent-capture keys aside) | TCC Screen Recording grant (`CGPreflight/RequestScreenCaptureAccess`), `NSScreenCaptureUsageDescription`; restart after granting (§4.3) |
| **App Sandbox** | **Do not enable on `tl` or on the verifier helper** | Sandbox suppresses Accessibility grants and blocks Apple Events to other apps; it would confine the *interpreter's* host calls, not guest code per se (§5) |

One-line answer: **ship `tl` with an empty entitlements dict; ship any
AppKit/AX/screenshot verifier as a separate, stable, Developer-ID-signed,
Hardened-Runtime, *unsandboxed* helper whose only entitlement is
`automation.apple-events` (and only if it truly sends Apple Events to other
apps).**

## 1. Where `tl` stands today (verified)

- `Makefile`: `clang -arch x86_64 -o tl src/tl.c src/host_call.s -ldl`, then
  `cp tl tl-run` / `tl-info` / `tl-list-imports`. **No `codesign` step, no
  entitlements file, no `.app` bundle.** `codesign -dv tl` →
  “code object is not signed at all” (macOS 15.8.5, Intel).
- Execution engine: interpreter loop in `src/tl.c`; `src/host_call.s` is a
  SysV call gate into *already loaded* host functions. No code emitter, no
  `MAP_JIT`, no anonymous `PROT_EXEC` cache.
- Guest segments are mapped by hand (anonymous `mmap` + `mprotect`).
  **Load-bearing caveat:** `prot_of()` (`src/tl.c:192`) preserves
  `VM_PROT_EXECUTE`, and the loader `mprotect`s segments to `initprot`
  (`src/tl.c:412,1544`), i.e. guest `__TEXT` ends up RX even though the
  interpreter only ever *reads* those bytes. Harmless in today's unsigned
  Intel build; under Hardened Runtime (required for notarization) unsigned
  anonymous RX pages risk `SIGKILL` (“Code Signature Invalid”), and on
  Apple Silicon they are simply illegal. **Fix the mapping (mask
  `PROT_EXECUTE` out — guest memory is data, Agent 14 §3.1), do not fix it
  with an entitlement.** Adding `allow-jit`/`allow-unsigned-executable-memory`
  to bless a mapping the interpreter never jumps into would be pure attack
  surface.

## 2. JIT: no entitlement, because there is no JIT

### 2.1 Interpreter (today)

- No generated code ⇒ no executable anonymous memory ⇒ **no
  `com.apple.security.cs.allow-jit`, no
  `com.apple.security.cs.allow-unsigned-executable-memory`, no
  `com.apple.security.cs.jit-write-allowlist`, and emphatically no
  `com.apple.security.cs.disable-executable-page-protection`** (Agent 14 §3.2,
  Agent 19 §5).
- The `host_call` trampolines call host functions inside signed, loaded
  images. That is ordinary code, not JIT emission, and needs no exception.
- Consequence: `tl` can be Developer-ID signed with `--options runtime`
  (Hardened Runtime) and an *empty* entitlements dict, notarized, and the
  interpreter runs unchanged (subject to the §1 `PROT_EXEC` masking fix).
  An entitlement-free hardened build is the *strongest* posture available
  and should be the shipped default.

### 2.2 If a JIT ever lands (future worker only, not `tl` today)

Only the binary that emits code gets, at its final `codesign`:
`com.apple.security.cs.allow-jit` + one large `MAP_JIT` arena +
`mprotect` W↔X flips (± Apple-Silicon `pthread_jit_write_protect_np` /
allowlist variant, Agent 19 §5.3). `allow-unsigned-executable-memory` only
with a written reason; `disable-executable-page-protection` never. The
interpreter, UI, and verifier binaries must **not** carry it — entitlements
are per-executable and do not inherit (Agent 14 §6.2, §12).

## 3. Loading AppKit

Two different sentences hide in “load AppKit”. They have opposite answers
about mechanism, same answer about entitlements: **none**.

### 3.1 Host-native AppKit (x86_64 slice, loaded by `tl` or a helper)

- Linking `-framework AppKit` or `dlopen("/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit")`
  from the x86_64 host needs **no entitlement**. AppKit lives in the dyld
  shared cache and is Apple-signed, so it passes Hardened-Runtime Library
  Validation by construction (only Apple-signed or same-Team-ID libraries
  load; AppKit is the former). Do **not** add
  `com.apple.security.cs.disable-library-validation` — that hole is for
  loading third-party/unsigned dylibs, which `tl` must never do from
  guest-influenced paths (Agent 14 §5).
- What loading AppKit *does* require is not an entitlement: an x86_64 slice
  (true on the Intel host), a live Aqua/GUI session when the connection to
  WindowServer is actually opened (first window / `NSApp` run — SSH,
  launchd-daemon and headless contexts fail for session reasons, not
  permission reasons; cf. Agent 33 §0, §3), and a stable process identity
  if TCC prompts are to name anything sensible (§4.4).
- A bare non-bundled `tl` *can* create windows, but its TCC identity is the
  fragile per-build cdhash of §4.4. Any real AppKit use should live in a
  small signed `.app` helper (broker/verifier), leaving core `tl` CLI-only
  and entitlement-free.

### 3.2 Guest arm64 AppKit (what a translated `.app` imports)

- **No entitlement on the host changes this.** Entitlements are kernel grants
  to the *host executable*; guest entitlements are never evaluated (manual
  loader ⇒ no `execve`, no AMFI, no Seatbelt derivation — Agent 14 §2, §6.1),
  and host entitlements cannot conjure an arm64 ObjC runtime inside an
  x86_64 interpreter. The blockers are structural — split-brain libobjc
  class tables, `isa` layout, IMP/block/ARC bridging, dyld umbrella
  loading, WindowServer session citizenship (Agent 17 §3–§5) — and
  entitlements appear nowhere in that list.
- The only architecturally honest route (Agent 17 §6.3 spike) is a **native
  broker process that itself loads host AppKit** (§3.1 — again, no special
  entitlement) and owns all real AppKit objects, with the interpreter
  speaking a proxy/IPC protocol. The broker is presented to the OS
  truthfully as the translator/broker, never impersonating the guest.

## 4. Accessibility / Automation / screenshot verification

Entitlements, `Info.plist` usage strings, and TCC grants are three different
mechanisms. Conflating them is the usual failure: people write a plausible
entitlement key, sign, get no prompt, and conclude “sandbox/HR broke it”.
Only Apple Events has a real entitlement in this whole section.

### 4.1 Accessibility — no entitlement exists

- Reading another app's AX tree (`AXUIElement*`), raising/controlling its
  windows, and posting synthetic events (`CGEventPost`,
  `CGRequestPostEventAccess`) are gated **solely** by the TCC Accessibility
  grant to the responsible process. There is no
  `com.apple.security.accessibility` key; inventing one does nothing.
- Request flow: `AXIsProcessTrustedWithOptions` with
  `kAXTrustedCheckOptionPrompt` (shows the “would like to control this
  computer using accessibility features” prompt / Settings entry), or
  `CGRequestPostEventAccess()` for event posting. Ungranted: AX calls fail
  (`kAXErrorCannotComplete` / not trusted) and `CGEventPost` drops events
  silently — no error surfaces in-process, so the verifier must check trust
  explicitly and fail loudly (Agent 33 §4).
- **Sandbox kills it** (see §5): a sandboxed assistive app cannot obtain the
  grant — the prompt is suppressed and trust stays false. The verifier must
  be unsandboxed.
- Listen-only event taps are a *different* TCC service (Input Monitoring,
  `CGRequestListenEventAccess`); posting is Accessibility. No entitlement
  for either.

### 4.2 Automation (Apple Events) — the one real entitlement

- Under Hardened Runtime, sending Apple Events **to another app** (e.g.
  driving System Events/Finder via `NSAppleScript`, ScriptingBridge,
  `osascript`-style events) silently fails (-1743, no prompt) unless the
  sending executable carries:

  ```xml
  <key>com.apple.security.automation.apple-events</key>
  <true/>
  ```

  Exact key, boolean `<true/>` — the string `"YES"` is the classic
  “invalid entitlement” trap. (Self-events and same-Team-ID processes are
  exempt; a verifier driving *other* apps is not.)
- Plus two non-entitlement requirements: `NSAppleEventsUsageDescription` in
  the helper's `Info.plist` (without it, no prompt is ever shown), and the
  user's per-target-app TCC **Automation** grant on first send.
- Least-privilege note: if AX alone answers the verification question
  (window exists, title, AXChildren), **omit this entitlement and never send
  Apple Events**. Grant it only to the helper that actually sends events.

### 4.3 Screenshot — no entitlement exists (for ordinary capture)

- Capturing the display or other apps' windows (ScreenCaptureKit
  `SCShareableContent`/`SCStream`, legacy `CGWindowListCreateImage` —
  deprecated since macOS 14, do not build new verification on it) is gated
  solely by the TCC **Screen Recording** grant. There is no
  `com.apple.security.screen-capture` key. (Apple-granted managed keys such
  as `com.apple.developer.persistent-content-capture` exist for
  remote-desktop-class products and are out of scope/not Developer-ID
  available by default.)
- Flow: `CGPreflightScreenCaptureAccess()` → `CGRequestScreenCaptureAccess()`
  → user grants in Privacy & Security → **restart the helper** (first-grant
  capture typically requires it; ScreenCaptureKit calls also trigger the
  prompt). Add `NSScreenCaptureUsageDescription` to `Info.plist`.
  Ungranted capture yields blank images / `SCStreamErrorDomain -3801`, not a
  crash — the verifier must preflight and report, not screenshot-and-hope.
  Recent macOS re-prompts periodically for persistent capture; the
  user-picked-source picker (`SCContentSharingPicker`) sidesteps some of
  this but is interactive, so for scripted verification budget for the
  recurring prompt (Agent 47's script assumes the same grants).
- Preferred verification order (fewest grants first): (1) snapshot the
  broker-owned window's own layer/backing offscreen — no Screen Recording
  grant needed, works headless; (2) ScreenCaptureKit on the helper's own
  window — grant needed; (3) full-display/other-app capture — grant needed,
  last resort.

### 4.4 Identity caveat (why the verifier is a bundle, not `tl` itself)

TCC grants key to the responsible process's bundle ID + Team ID + designated
requirement. The bare `tl` binary has no bundle ID and, ad-hoc/unsigned,
its requirement is its cdhash — *every rebuild silently invalidates grants*
(Agent 33 §1). It also cannot be named in an MDM PPPC profile or picked
normally in Settings. So even though bare `tl` *can* be AX/SR-trusted,
grants will not survive development. The verifier helper therefore needs:
stable bundle ID, Developer-ID signing (same identity across builds), its
own `Info.plist` usage strings — and to be launched such that it *is* the
responsible process (LaunchServices launch of its `.app`, not merely a
child whose prompts get attributed to `tl`/Terminal; verify attribution in
Console/`tccd` logs, Agent 33 §2). A grant given to the helper arms only
the helper — critically, it must **not** be given to in-process `tl`, where
every translated guest would inherit it (Agent 14 §9, Agent 33 §0).

## 5. Sandbox profile effects (`com.apple.security.app-sandbox`)

App Sandbox is itself an entitlement, and it is the one entitlement whose
*presence* breaks §4. It applies a Seatbelt profile to the whole process at
exec — irreversibly, per-process. There is no per-guest profile available
mid-process (Agent 14 §9).

| Surface | Sandboxed effect | Consequence for us |
|---|---|---|
| Files | Container-masked home; only user-selected (open-panel/drag, security-scoped bookmarks) or granted paths readable | Breaks the core CLI contract `tl-run <arbitrary path>`. Would need `com.apple.security.files.user-selected.read-only` machinery even to read the guest |
| Network | Denied unless `com.apple.security.network.client` | Guest sockets are forwarded *in-process*, so this gates the guest too — via the host's identity, the wrong granularity |
| **Accessibility** | **Assistive apps cannot be sandboxed**: prompt suppressed, trust never granted, AX control of other apps fails | Verifier/helper **must not** be sandboxed. No entitlement buys this back |
| **Automation** | Sending Apple Events to other apps blocked unless `com.apple.security.temporary-exception.apple-events` (per-target bundle IDs) or `com.apple.security.scripting-targets` | Deprecated, review-hostile exceptions (esp. System Events/Finder); avoid by keeping the verifier unsandboxed and using only §4.2 |
| Screenshot | Screen Recording TCC still applies and capture can work sandboxed | Moot in the same process as AX with the sandbox on — but proves the split: sandbox is per-binary, so choose per binary |
| AppKit own windows | Works (all MAS apps do this) | Irrelevant to the interpreter; the broker could be sandboxed, the verifier cannot |

**Decision:** no App Sandbox on `tl` (CLI, Developer-ID distribution outside
the MAS — sandbox is an MAS mandate, not a notarization requirement), and no
App Sandbox on the AX/Automation/screenshot helper. If a future sandboxed
UI front-end appears, it gets `app-sandbox` + `files.user-selected.read-only`
(+ `network.client` only if brokered networking is a deliberate, prompted
feature) and **nothing else from this note** — it never does AX, Apple
Events, or capture itself. Note the honest limit: sandboxing the *host*
does not sandbox *guest semantics* — guest syscalls land via host
trampolines in the host process, so real per-guest confinement still needs
the separate worker/broker split (Agent 14 §9, §11), not an entitlement on
`tl`.

## 6. Recommended entitlement files (exact)

Core interpreter — today and shipped (empty; sign with `--options runtime`
for notarization, no exceptions):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <!-- intentionally empty: interpreter, no JIT, no AppKit, no TCC asking -->
</dict></plist>
```

Verifier/broker helper (native x86_64 `.app`, Developer-ID, Hardened Runtime,
**no** `app-sandbox`), only if it sends Apple Events to other apps:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>com.apple.security.automation.apple-events</key>
    <true/>
</dict></plist>
```

…with `Info.plist`: `NSAppleEventsUsageDescription` (if the above),
`NSScreenCaptureUsageDescription` (if capturing). Nothing else. In
particular **never** on any shipped binary: `allow-jit` /
`allow-unsigned-executable-memory` (until §2.2 actually happens, worker
only), `disable-library-validation`, `disable-executable-page-protection`,
`allow-dyld-environment-variables`, `get-task-allow` (release), and no
`temporary-exception.*` keys.

## 7. Signing/verification checklist

```sh
# inside-out, main executable LAST with its entitlements; re-signing without
# --entitlements silently strips them (Agent 19 §5.1) — verify what landed:
codesign --force --options runtime --timestamp \
  --sign "Developer ID Application: …" --entitlements tl.entitlements tl
codesign -d --entitlements :- tl        # expect: (empty)
codesign -d --entitlements :- 'tl-verify.app'   # expect: automation key only, if used
spctl --assess --type execute -vv tl    # Gatekeeper view
```

Functional gates (unsigned-dev passing proves none of this):

1. Hardened build runs `tl-run hello` — catches the §1 guest-`PROT_EXEC`
   issue and any accidental JIT-entitlement dependence.
2. Helper, fresh TCC state (`tccutil reset Accessibility`,
   `tccutil reset ScreenCapture`): AX prompt appears and grant survives a
   rebuild under the same Developer-ID identity; AX tree of a test app
   reads back. Sandboxed variant demonstrably fails this — record it, ship
   unsandboxed.
3. Screenshot: preflight false → request → grant → helper restart → capture
   of the test window is non-blank. Blank/black = treat as FAIL with the
   TCC reason printed, per Agent 47's script contract.
4. Automation (if entitlement claimed): without it under HR, send fails
   silently (-1743); with it + usage string, per-target prompt appears.

## 8. Handoffs

- **Build/packaging:** implement §6–§7 (inside-out signing, per-binary
  entitlements, `codesign -d --entitlements :-` assertion in CI); add the
  §1 `PROT_EXEC` masking fix before the first hardened build.
- **GUI/broker & verification agents:** own the helper bundle, its
  `Info.plist` strings, launch-as-responsible-process mechanics, and the
  §4.3 preference order (offscreen snapshot before Screen Recording).
- **JIT roadmap:** §2.2 is the *only* path that adds `allow-jit`, and only
  to a future emitting worker — not retroactively to `tl`.
