# 33 — TCC: the responsible process is the `tl` binary (no bundle ID, ad-hoc)

Agent 33/50 · TranslationLayer app-support series
Scope: what macOS TCC (Transparency, Consent, and Control) does when the
*host* process is the bare `tl` CLI binary — no `.app` bundle, no
`Info.plist`, hence **no bundle ID**, and (if signed at all) only an
ad-hoc signature. Covers exactly three capabilities the app work needs:
connecting to WindowServer, posting synthetic events (Accessibility),
and taking a screenshot (Screen Recording). Guest-side identity is
covered only where it collides with `tl`'s.

## 0. TL;DR

- **TCC responsible process = the `tl` binary** in the case this note
  assumes (tl launched by launchd/a GUI agent, or otherwise established
  as its own responsible process). Its bundle id will be **none/adhoc**:
  no bundle → no `CFBundleIdentifier`; ad-hoc signing → no Team ID and
  the designated requirement defaults to the cdhash of that exact build.
  Every TCC prompt and every grant therefore names (or should name) `tl`,
  keyed to a fragile, per-build identity (§1, §2, §7).
- **Can it connect to WindowServer? Yes — not TCC-gated.** Opening the
  SkyLight/CoreGraphics connection to WindowServer in an Aqua (GUI)
  session needs no TCC grant and produces no prompt and no TCC.db row.
  Failures there are session failures (SSH/launchd without an Aqua
  session), not permission failures (§3).
- **Accessibility for synthetic events: gated.** Posting `CGEvent`s to
  the HID/session tap and driving other apps through the Accessibility
  API require Accessibility trust (`kTCCServiceAccessibility`, surfaced
  on modern macOS also as the PostEvent check). Ungranted, events are
  silently dropped — `CGEventPost` returns `void`, nothing errors (§4).
- **Screen recording for screenshot: gated.** Capturing the display or
  other apps' windows requires Screen Recording
  (`kTCCServiceScreenCapture`, “Screen & System Audio Recording” in
  recent Settings UI). Ungranted, capture does not crash: it returns
  blank/black images (legacy CG) or `SCStreamErrorDomain -3801`
  “user declined” (ScreenCaptureKit) (§5).
- The two gated capabilities are **separate TCC services, separate
  prompts, separate toggles** — one grant never implies the other.
- One grant recorded against `tl` arms **every translated guest**,
  because guest code runs in `tl`'s process and presents `tl`'s
  identity. There is no per-guest TCC identity to grant instead (§8).

## 1. What `tl`'s identity actually is

As built today (`Makefile`): `clang -arch x86_64 -o tl src/tl.c
src/host_call.s -ldl`, **no `codesign` step at all** — verified locally:
`codesign -dvv tl` → “code object is not signed at all”, a thin x86_64
executable, and `tl-run`/`tl-info`/`tl-list-imports` are byte copies
(`cp tl tl-run`, …). There is no bundle anywhere in this picture:

| Identity field | Bundled app (normal case) | `tl` (this case) |
|---|---|---|
| `CFBundleIdentifier` | `com.example.App` from `Info.plist` | **none** — no plist to read |
| Signing identifier | bundle id, Team-ID-bound | linker/adhoc default (executable name) if signed at all |
| Team ID | Developer ID team | **none (adhoc)** — no certificate |
| Designated requirement (what TCC stores) | `identifier "…" and anchor apple generic and certificate leaf = H"…"` | `cdhash H"…"` — hash of this exact build's code |
| Display name in prompts/Settings | product name + icon | bare `tl` (generic icon); argv[0] is not the identity |

Consequences that follow mechanically (expanded in §7):

- TCC has nothing stable to key a grant on except **path and/or
  cdhash**. An ad-hoc build's DR is its cdhash, so *every rebuild*
  (`make` after any source change, even a comment that lands in the
  binary) mints a new identity and silently invalidates grants recorded
  against `tl` itself. The Settings toggle may still show the old entry
  enabled while `tccd` rejects the new build (“Failed to match existing
  code requirement”).
- `tccutil reset <Service> <bundle-id>` cannot address `tl`: it resolves
  bundle identifiers via LaunchServices and answers “No such bundle
  identifier”. Reset is all-clients (`tccutil reset Accessibility`) or
  done by removing the entry in System Settings.
- It cannot be pre-approved by an MDM PPPC profile (those pin bundle
  id + Team ID) and does not appear in the Settings `+` picker's app
  list; adding it means Cmd-Shift-G to the bare binary's path, or simply
  approving the prompt `tl` itself raises.
- Softening this without a bundle is possible but is a signing decision,
  not a TCC one: `codesign --sign - --identifier tl
  -r='designated => identifier "tl"'` gives an identifier-only DR that
  survives rebuilds (weaker than Developer ID — anyone can sign a binary
  claiming that identifier, and path keying still applies). Recorded
  here as the known workaround; not adopted by this note.

## 2. Responsible process: `tl`, with one load-bearing caveat

TCC never judges the process that makes the call. It judges the
**responsible process** — the process the kernel/`tccd` walks up the
ancestry to (launchd lineage, LaunchServices launch, explicit
`responsibility_spawnattrs_setdisclaim`). The task premise for this
series, and the case above, is:

> **tl is its own responsible process** → prompts name `tl`, grants (and
> their cdhash fragility, §1) attach to `tl`, and guest code running in
> `tl` inherits them wholesale.

Measured behaviour on current macOS adds the caveat that makes
Field debugging painful if unstated: **a CLI binary launched from a
terminal inherits the terminal as responsible process** (Terminal.app,
iTerm2, WezTerm…), and one launched over SSH inherits
`/usr/libexec/sshd-keygen-wrapper` — whatever the binary's signature.
In those runs the grant attaches to the terminal/wrapper, not to `tl`,
and *that* is why “I granted Screen Recording and `tl` still can't
capture” reports alternate between machines. This note therefore treats
“responsible = `tl`” as the launchd/agent/detached case and requires
`tl`'s diagnostics to **name the actual responsible process** (§9)
rather than asserting `tl` in prose. Verify on the target OS before
relying on either row:

| `tl` launched from | Responsible process (typical) | Who must be granted |
|---|---|---|
| launchd job / GUI agent / disclaimed spawn | **`tl` itself** | `tl` (cdhash-fragile, §7) |
| Terminal.app / iTerm2 / WezTerm shell | the terminal app | the terminal (survives `tl` rebuilds) |
| SSH session | `sshd-keygen-wrapper` | that wrapper (no prompt possible in-session) |
| a granted GUI app (shell child) | that app (unless disclaimed) | that app |

Nothing in §3–§5 changes with the row: only *whose name is on the
toggle* does.

## 3. Can it connect to WindowServer? Yes — not TCC-gated

Connecting to WindowServer is how every GUI process joins the session:
AppKit/`NSApplication` or the CGS layer underneath
(`CGSMainConnectionID`, SkyLight) opens a Mach bootstrap connection,
negotiated against the process's audit token and Aqua session. **No TCC
service is consulted for the connection itself:**

- No prompt, no TCC.db row, no Settings toggle for “talk to
  WindowServer”. Any process running in the console user's Aqua session
  may connect, create windows/layers, and receive its own events.
- TCC enters only at the *capability* edges behind the connection:
  capturing window **content** (§5), posting synthetic **input** (§4),
  reading other apps' elements via AX (§4), observing global key/mouse
  taps (Input Monitoring, §4.3).
- Because `tl` has no bundle, the connection is anonymous-but-
  attributable: windows belong to `tl`'s pid, the app has no Dock
  identity/bundle-derived name or icon, and activation/focus behaviour
  is that of a background CLI process. That is a WindowServer/activation
  quirk, not a permission denial — `agents/17-frameworks-gui.md` §5
  covers the session consequences.

Real prerequisites and failure modes (none of them TCC):

- **An Aqua session must exist.** From SSH, cron, or a launchd job in
  the wrong domain there is no WindowServer to connect to; the call
  fails/hangs before TCC is relevant, and *no grant fixes it*.
  `tl` must detect “no GUI session” and say so, distinctly from
  “permission denied”.
- The connection is per-audit-token: WindowServer attributes every
  window `tl` (and therefore every guest window it brokers) creates to
  `tl`/the responsible process — there is no API to present a guest's
  bundle identity, and §13 of `agents/14-signing-sandbox.md` forbids
  impersonating one.

## 4. Accessibility for synthetic events: gated

### 4.1 What is gated

Two overlapping checks guard synthetic input on current macOS, both
living under the Accessibility pane / `kTCCServiceAccessibility` family
(`tccd` logs show them as `kTCCServiceAccessibility` and
`kTCCServicePostEvent`):

- **Accessibility trust** (`AXIsProcessTrusted`): required to *drive
  other apps* — `AXUIElement` attribute reads/writes, `CGEventPost` to
  the HID/session tap (`kCGHIDEventTap`/`kCGSessionEventTap`, the
  default `CGEvent.post(tap:)`) that should reach other processes.
- **PostEvent preflight** (macOS 10.15+): `CGPreflightPostEventAccess()`
  / `CGRequestPostEventAccess()` — the same grant, asked as its own
  service; check both, do not assume one subsumes the other on every OS.

Ungranted behaviour is **silent failure, the worst kind**: `CGEventPost`
returns `void` and the event simply never arrives; AX calls return
`kAXErrorAPIDisabled` (-25211). A guest can run for hours “clicking”
nothing. Self-targeted events (posted to `tl`'s own pid) do not need
this trust and must not be misdiagnosed as proof of a grant.

### 4.2 Detection and prompting (host-side, in `tl`)

```c
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>

BOOL trusted = AXIsProcessTrusted();                       // no prompt
if (!trusted)
    trusted = AXIsProcessTrustedWithOptions(
        @{ (__bridge id)kAXTrustedCheckOptionPrompt: @YES });  // prompts, async
BOOL canPost = CGPreflightPostEventAccess();               // macOS 10.15+
if (!canPost) CGRequestPostEventAccess();
```

Rules: preflight **without** prompting anywhere a prompt cannot be
answered (launchd/SSH — the prompt is suppressed and the call just
keeps returning `NO`); prompt only from an interactive GUI session; and
poll afterwards instead of trusting the synchronous return (approval in
Settings takes effect without relaunch on recent macOS, but the prompt
API's return value is “trusted now”, not “will be trusted”).

### 4.3 Neighbouring gate: Input Monitoring ≠ posting

*Listening* (global event taps, `CGEventTapCreate` for key/mouse
observation) is a different service, `kTCCServiceListenEvent`
(`CGPreflightListenEventAccess`/`CGRequestListenEventAccess`). Holding
Accessibility lets `tl` *send*; it does not let it *hear*. Any
guest-facing design that both injects and observes input needs both
grants, checked separately. Conflating them is a recurring bug.

## 5. Screen Recording for screenshot: gated

### 5.1 What is gated

`kTCCServiceScreenCapture` guards reading pixels that are not `tl`'s
own: `CGWindowListCreateImage` over other apps/the display,
`CGDisplayCreateImage` (deprecated), and ScreenCaptureKit
(`SCShareableContent`, `SCScreenshotManager`, `SCStream`). Window
*metadata* (`CGWindowListCopyWindowInfo`: ids, bounds, owner pid) is
largely listable without the grant; window *titles and thumbnails*
and all pixel content are not reliably so.

### 5.2 Ungranted behaviour — blank, not an error (legacy) / -3801 (SCK)

- Legacy CG capture: images come back black/empty (or `NULL`); the
  call “succeeds” with useless pixels. A screenshot-verification loop
  that trusts exit status will pass vacuously — compare content.
- ScreenCaptureKit: stream start / content fetch fails with
  `SCStreamErrorDomain Code=-3801`, “The user declined TCCs for
  application, window, display capture”.
- Nuance to verify, not to rely on: capturing `tl`'s *own* windows
  with legacy CG APIs has historically been permitted without Screen
  Recording. Since brokered guest windows are `tl`-owned windows, an
  own-window screenshot path may appear to work ungranted while
  display/other-app capture does not — and ScreenCaptureKit checks
  preflight regardless. Treat any such exemption as OS-version-specific
  behaviour to measure (§10), never as a design foundation.

### 5.3 Detection and prompting

```c
#import <CoreGraphics/CoreGraphics.h>
BOOL canCapture = CGPreflightScreenCaptureAccess();        // macOS 10.15+ (15: canonical)
if (!canCapture) canCapture = CGRequestScreenCaptureAccess();  // prompts once
```

Same prompting discipline as §4.2: in a non-GUI session the request
cannot be answered; `tl` must print *who* to grant (the responsible
process per §2 — `tl`, the terminal, or the SSH wrapper) and exit with
a named diagnostic instead of emitting blank PNGs.

### 5.4 Spawning `screencapture` does not launder the identity

`/usr/sbin/screencapture` is a child process: it inherits `tl`'s
responsible process, so it is exactly as gated as an in-process capture,
and on current macOS it rides the same ScreenCaptureKit/TCC stack.
Shelling out to it (or to `osascript` for AX) moves the failure, and
adds a second identity problem (the child's own record vs. the
responsible ancestor's). Preflight in `tl` itself; do not delegate
permission-seeking to a subprocess.

## 6. Summary matrix

| Capability | TCC-gated? | Service | Preflight API | Ungranted symptom |
|---|---|---|---|---|
| Connect to WindowServer / create windows | **No** | — | — | — (fails only without an Aqua session) |
| Synthetic events to other apps (`CGEventPost` HID) | **Yes** | Accessibility / PostEvent | `AXIsProcessTrusted`, `CGPreflightPostEventAccess` | events silently dropped |
| Drive other apps via AX (`AXUIElement*`) | **Yes** | Accessibility | `AXIsProcessTrusted` | `AXError -25211` |
| Observe global key/mouse taps | **Yes** (separate) | ListenEvent (Input Monitoring) | `CGPreflightListenEventAccess` | tap sees nothing |
| Screenshot display / other apps | **Yes** | ScreenCapture | `CGPreflightScreenCaptureAccess` | blank/black pixels, or SCK `-3801` |
| List window ids/bounds/owner | mostly no | — | — | titles/thumbnails may be absent |

## 7. Effects of “bundle id: none / adhoc”, collected

1. **Per-build grants.** A grant recorded against `tl` itself is pinned
   to the cdhash DR (§1): `make` → new cdhash → grant stops matching,
   no error anywhere except `tccd`'s log. Expect “I granted it
   yesterday” after every rebuild. (Grants recorded against a terminal
   ancestor do *not* have this problem — §2's table cuts both ways.)
2. **Anonymous prompts.** The consent dialog/Settings entry shows the
   bare name `tl` with a generic icon and no product description; users
   cannot tell which guest asked (§8). There is no usage-description
   string to explain it — those exist only for camera/mic/location-class
   services, not Accessibility/Screen Recording.
3. **No programmatic addressing.** No bundle id ⇒ no
   `tccutil reset <service> tl…`, no MDM PPPC pre-approval, no
   `x-apple.systempreferences:` deep link that names `tl` specifically
   (open the pane; the user finds/toggles the entry).
4. **Copies are indistinguishable.** `tl-run`/`tl-info` are byte copies
   of `tl`: same cdhash, same DR. TCC cannot (and need not) tell them
   apart; path-keyed records, where they exist, are per-path.
5. **Unsigned today is worse than adhoc.** §1's verified state (no
   signature at all) leaves TCC nothing to pin but path heuristics;
   any move to adhoc signing should be deliberate, stable-path, and —
   if rebuild-surviving grants matter — use the explicit-identifier DR
   of §1 or a real Developer-ID bundle. That decision belongs to the
   signing agent (`agents/14-signing-sandbox.md` §6/§12), flagged here
   because TCC is where its absence bites first.

## 8. Security consequence: one grant arms every guest

Guest (translated arm64) code executes inside `tl` with `tl`'s identity
and grants. Therefore:

- A guest that calls `CGEventPost`, AX, or ScreenCaptureKit **succeeds
  exactly when `tl` is granted**, and the system prompt — if any guest
  path triggers one — names `tl`/the terminal, never the guest. Consent
  given “for my screenshot tool” silently covers the next untrusted
  binary `tl` runs.
- TCC cannot be subdivided per guest from `tl`'s side: there is no API
  to mint, delegate, or scope a grant. The only boundary is `tl`'s own
  broker (agent 14, §9/§11): preflight in host code before forwarding
  any guest reach for these APIs, apply per-guest GuestGate consent on
  top of the OS grant, and log it. Default for an unconsented guest:
  fail the translated call closed with a named diagnostic, never fall
  through to the ambient `tl` grant.
- Never present a guest's identity to TCC/WindowServer to “fix” the
  attribution (agent 14 red line 4; agent 17 §7). The honest
  attribution is `tl`, and the prompt copy must say untrusted guest
  code inherits it.

## 9. Operational rules for `tl`

1. **Preflight, don't discover.** At startup of any path that needs
   input injection or capture, call the §4.2/§5.3 preflights in host
   code and fail fast with: capability, API result, and the *actual
   responsible process to grant* (§2) — resolved at runtime, named in
   the message (“grant Screen Recording to Terminal in System Settings
   → Privacy & Security”, “…to `tl`”, “…to
   `/usr/libexec/sshd-keygen-wrapper`”) — never a hard-coded “grant it
   to tl”.
2. **Prompt only where a human can answer** (interactive Aqua session);
   in launchd/SSH/CI contexts, print the instruction and exit non-zero.
   A suppressed prompt that returns `NO` forever looks identical to a
   denial and must be reported as “cannot prompt here”.
3. **Blank ≠ success.** Screenshot paths must sanity-check pixels
   (non-uniformity / expected-size) and treat all-black as
   permission-denied until preflight says otherwise.
4. **Rebuilt? Re-grant.** If `tl` is its own responsible process,
   document that a rebuild invalidates its grants (§7.1) and surface a
   one-line hint when preflight flips from granted to denied across
   runs. Do not auto-strip/re-sign the binary at runtime to chase a
   grant (agent 14 red lines).
5. **No identity laundering.** No `screencapture`/`osascript` subprocess
   delegation (§5.4), no injecting into a granted app to borrow its
   identity, no SIP/Gatekeeper weakening (agent 14 §8/§13).

## 10. Open questions / reject criteria (verify on the Intel host)

Target host per README: Intel macOS 15.8.5, `tl` built unsigned. Before
any app-support milestone depends on §3–§5, measure, per launch context
in §2's table: (a) does WS connect + window creation succeed from a
bare CLI `tl` with zero grants; (b) which process a prompt actually
attaches to, and whether `AXIsProcessTrusted`/`CGPreflight…` in `tl`
agree with the terminal's toggle; (c) own-window vs other-app capture
behaviour without Screen Recording (§5.2 nuance); (d) whether an
ad-hoc `codesign -` build changes any of (a)–(c) vs today's unsigned
build, and whether the §1 identifier-DR actually survives a rebuild on
this OS. Record results against this note; if (b) shows the terminal
always wins on 15.x, §2's premise row should be narrowed accordingly —
the §4/§5 gates and §7 fragility apply unchanged to whichever process
ends up responsible.

## References (Apple documentation titles; consult current SDK/docs)

- “AXIsProcessTrusted / AXIsProcessTrustedWithOptions” (ApplicationServices/HIServices); `kAXErrorAPIDisabled`.
- “CGPreflightScreenCaptureAccess / CGRequestScreenCaptureAccess”, “CGPreflightPostEventAccess / CGRequestPostEventAccess”, “CGPreflightListenEventAccess / CGRequestListenEventAccess” (CoreGraphics).
- ScreenCaptureKit: `SCShareableContent`, `SCScreenshotManager`, `SCStreamErrorDomain` (-3801).
- “Transparency, Consent, and Control (TCC) database” (`~/Library/Application Support/com.apple.TCC/TCC.db`; SIP-protected writes), `tccutil reset`.
- Code signing designated requirements / cdhash (`codesign -d -r-`, `-dvv`); responsible-process inheritance (`responsibility_spawnattrs_setdisclaim`; `POSIX_SPAWN_SETEXEC`).
- Companion notes: `agents/14-signing-sandbox.md` §9 (TCC attribution & guest inheritance), `agents/17-frameworks-gui.md` §5 (WindowServer session).
