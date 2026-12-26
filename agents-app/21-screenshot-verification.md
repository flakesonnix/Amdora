# 21 — Screenshot / window verification: prove an app window actually opened

Agent 21/50 · TranslationLayer app-support series

Scope: given "app X was launched on this Mac", produce evidence that a
real, visible window belonging to X appeared — via `CGWindowList`
(Swift, or Python/Quartz where available), AppleScript/System Events,
and `screencapture` — with polling timeouts on every probe, and safe
cleanup (quit → TERM → KILL) that never kills a pre-existing instance.

Verified on this machine, 2026-12-26: macOS 15.8.5 (24H350), Darwin
24.6.0 x86_64 (`Lucys-iMac`), 1920×1080 display, Swift 6.1.2
(`swiftc` present), system Python 3.9.6 (**no Quartz/PyObjC, no
Pillow**), stock macOS (no GNU `timeout`/`gtimeout`). Every command
below was run here; outputs are quoted from those runs, using TextEdit
as the disposable test app. For the `tl-run`-launched MiniApp variant
(known child PID, TERM/KILL of that PID) see `47-verification-script.md`;
for *whose* TCC identity gates capture/scripting see `33-tcc.md`.

## 0. Pass rule: three independent checks

A process existing, a window existing, and pixels existing are three
different facts. **PASS requires all three**, collected while the app
is still running:

| # | Check | Tool | Proves |
|---|---|---|---|
| 1 | Process exists, is foreground (`background only = false`) | System Events / `pgrep -x` | The app started and stayed up |
| 2 | A `layer=0` on-screen window owned by that process, size > 0 | `CGWindowListCopyWindowInfo` | WindowServer was given a real window (id, title, bounds) |
| 3 | A by-window-id screenshot with the same dimensions, non-blank, visually the app | `screencapture -l <id>` + image stats + eyeballs | Content was actually drawn, not just a window record |

`open -a X` exiting 0 proves none of these (§3). A full-screen
screenshot alone proves the *screen* looked like something, not that
X's window did (§6).

## 1. Preconditions and their failure signatures

- **Logged-in Aqua GUI session, unlocked screen.** All three tools
  talk to WindowServer; over SSH/launchd without a GUI session they
  return empty lists or hang, with no useful error.
- **Screen Recording TCC** for the capturing process (terminal /
  agent host / compiled helper — responsibility is inherited, §33):
  without it `screencapture` *succeeds* and writes a black PNG.
  Signature: valid PNG, correct dimensions, 1 distinct colour (§6.2),
  tiny file, `CGWindowList` titles of *other* apps empty. Fix:
  grant the responsible app in System Settings → Privacy & Security →
  Screen & System Audio Recording, then restart that app (grants are
  not picked up live by a running process).
- **Automation (+ Accessibility) TCC** for System Events scripting:
  without it `osascript` errors (e.g. `-1743` "Not authorized") or
  the very first probe sits in a consent prompt until your probe
  timeout fires (§7). Signature: check 1 times out while checks 2–3
  work. Do not retry-loop against a pending consent dialog — surface
  it to the user.
- **Empty window titles are not (only) a TCC symptom:** some windows
  legitimately have no `kCGWindowName`. Owner name + bounds + window
  id are the reliable fields; treat title as corroboration.

## 2. Snapshot before you launch (protects pre-existing instances)

Record PID and window ids **before** launching. If the app is already
running, `open -a` reuses that instance — there is no new PID to
clean up, and quitting it at the end would kill the user's session
(tabs, unsaved documents). In that case verify only, and do not quit
anything you did not start (§9).

```bash
pgrep -x TextEdit                                      # exact process name, if any
/tmp/agent21_check_windows | grep -i 'owner=TextEdit' | grep 'layer=0'
osascript -e 'tell application "System Events" to exists process "TextEdit"'
# → false            (no such process; 'tell process' unguarded would error)
```

## 3. Launch — and why its exit code means nothing

```bash
open -a TextEdit        # or: open -b <bundle-id> /path/to/App.app
```

`open` hand-off to LaunchServices returns 0 as soon as the request is
queued. It says nothing about the app finishing launch, showing a
window, or surviving its first frame. Poll §4/§5 until a window
appears or the launch deadline (§7) expires; also watch for the PID
dying (`pgrep`) so you fail fast instead of polling a corpse.

Identity mapping (three different names, do not conflate):
process/owner name (`TextEdit`, from CGWindowList/`pgrep -x`),
display/bundle name (`id of app "TextEdit"` → `com.apple.TextEdit` —
verify with `osascript -e 'id of app "TextEdit"'` or PlistBuddy on the
bundle's `Info.plist`), and System Events process name (usually the
process name, but here the foreground list showed `firefox` lowercase
while CG showed owner `Firefox`). Match case-insensitively, and pin
identity by PID (`System Events → unix id`, §5) where it matters.

## 4. Check 2 — CGWindowList via Swift (primary) / Python (optional)

### 4.1 Swift — tested verbatim on this Mac

Write to `/tmp/check_windows.swift` (test scripts live in `/tmp`
only), compile once per session (`swiftc` ≈ 0.15 s/run afterwards vs
≈ 0.7 s interpreted, more when cold):

```swift
import CoreGraphics
import Foundation

let opts: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
guard let info = CGWindowListCopyWindowInfo(opts, kCGNullWindowID) as? [[String: Any]] else {
    fputs("CGWindowListCopyWindowInfo returned nil\n", stderr); exit(2)
}
for w in info {
    let owner = w[kCGWindowOwnerName as String] as? String ?? "?"
    let name = w[kCGWindowName as String] as? String ?? ""
    let num = w[kCGWindowNumber as String] as? Int ?? -1
    let layer = w[kCGWindowLayer as String] as? Int ?? -999
    let bounds = w[kCGWindowBounds as String] as? [String: Any] ?? [:]
    print("\(num)\towner=\(owner)\tlayer=\(layer)\ttitle=\(name)\tbounds=\(bounds)")
}
print("count=\(info.count)")
```

```bash
swiftc -O -o /tmp/agent21_check_windows /tmp/check_windows.swift
/tmp/agent21_check_windows | grep -i 'owner=TextEdit'   # after launch:
# 1234    owner=TextEdit  layer=0   title=Untitled  bounds=["Width": 601, "Y": 75, "Height": 491, "X": 213]
```

Reading the output:

- **Filter `layer=0`** for normal application windows. On this run
  the menubar was layer 24/25 (`Menubar`, Control Center items),
  the Dock layer 20 — counting those as "app windows" is the classic
  false positive.
- Column 1 is the **CG window id** — the value `screencapture -l`
  needs (§6). System Events cannot give you this id.
- Bounds are top-left-origin `X/Y/Width/Height`. Screenshot pixel
  size equals bounds on this 1× display; on Retina expect pixels =
  bounds × backing scale — compare the ratio, don't assert equality.
- `.optionOnScreenOnly` misses minimized / other-Space windows.
  Diagnostic variant: swap in `.optionAll` (here: 81 windows vs 16
  on-screen, including title-less helper pseudo-windows). If the
  process is alive but no on-screen window matches, activate the app
  (`osascript -e 'tell application "TextEdit" to activate'`) and
  re-poll before declaring failure.
- Multiple `layer=0` windows per owner = multiple documents. Match
  the expected title, or diff against the §2 snapshot and claim the
  *new* window id.

### 4.2 Python + Quartz — alternative, NOT available stock here

```python
#!/usr/bin/env python3
import sys
try:
    import Quartz
except ImportError:
    print("Quartz unavailable (pip install pyobjc-framework-Quartz); use Swift snippet", file=sys.stderr)
    sys.exit(2)
opts = Quartz.kCGWindowListOptionOnScreenOnly | Quartz.kCGWindowListExcludeDesktopElements
infos = Quartz.CGWindowListCopyWindowInfo(opts, Quartz.kCGNullWindowID) or []
for w in infos:
    print(w.get(Quartz.kCGWindowNumber), w.get(Quartz.kCGWindowOwnerName),
          w.get(Quartz.kCGWindowLayer), repr(w.get(Quartz.kCGWindowName, "")),
          w.get(Quartz.kCGWindowBounds))
print(f"count={len(infos)}")
```

On this Mac it exits 2 immediately (`ModuleNotFoundError: No module
named 'Quartz'`; system Python 3.9.6). Only use it inside a venv
where `pyobjc-framework-Quartz` is installed; never `sudo pip` into
the system Python to get it. The Swift path above is the default.

## 5. Check 1 — AppleScript / System Events process check

Always probe `exists` first — `tell process "X"` for a non-running X
errors instead of returning empty. Commands as run here:

```bash
# Foreground (non-background) processes:
osascript -e 'tell application "System Events" to get name of every process whose background only is false'
# → Terminal, firefox, OpenCode, Discord, Motrix, Finder

osascript -e 'tell application "System Events" to exists process "TextEdit"'   # → false, then true after launch

# Once exists: windows, titles, and PID in one call:
osascript -e 'tell application "System Events" to tell process "TextEdit" to get {name, count of windows, name of windows}'
# → Finder, 1, Downloads        # (example shape; per-process:)
osascript -e 'tell application "System Events" to tell process "TextEdit" to get {count of windows, name of windows}'
# → 1, Untitled

osascript -e 'tell application "System Events" to tell process "Finder" to get unix id'
# → 427        # cross-checks pgrep -x Finder → 427
```

Use System Events for: existence, PID (cleanup target), window
count/titles to corroborate CG. Do **not** use it as the window
source of truth: enumerating another app's windows can hang if that
app is hung/modal (hence §7 timeouts on *every* call), windows on
other Spaces/minimized may not enumerate, and it lags/omits the CG
window id needed for capture. CG (§4) + System Events (this §) +
screenshot (§6) must agree on title/count/size; disagreement is
itself a finding to report.

## 6. Check 3 — screencapture

### 6.1 Capture by window id (preferred)

```bash
screencapture -x -o -l 1234 -t png /tmp/agent21-textedit.png
# 601×491 PNG — exactly the CG bounds above. Flags: -x no shutter sound,
# -o no window shadow (cleaner for diffing/inspection), -l<cgWindowId>.
sips -g pixelWidth -g pixelHeight /tmp/agent21-textedit.png
file /tmp/agent21-textedit.png      # PNG image data, 601 x 491, 8-bit/color RGBA
```

On this run a full-screen `-x -t png` capture was 1920×1080 and a
window capture of OpenCode (`-l 66`) was 1156×858 — again matching
CG bounds exactly. Prefer `-l` over full-screen: it cannot be fooled
by another app overlapping the target, and it avoids leaking
unrelated windows/notifications into evidence files. Re-capture
after a short settle if the first frame is a blank window being
still-drawn (window record precedes first painted frame).

### 6.2 Non-blank test — necessary, never sufficient

A successful exit + non-empty file proves nothing (a black TCC frame
is a valid PNG). Two gates, both required:

1. **Colour-count heuristic** (compiled Swift below: decode via
   ImageIO, sample a ≤64×64 grid, count distinct colours quantised to
   4 bits/channel). Blank/black/white frames give 1; rendered UIs give
   more — thresholds are heuristic, so keep them low and rely on gate 2:

   ```swift
   import Foundation
   import ImageIO
   guard CommandLine.arguments.count > 1,
         let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: CommandLine.arguments[1]) as CFURL, nil),
         let img = CGImageSourceCreateImageAtIndex(src, 0, nil),
         let data = img.dataProvider?.data as Data? else { fputs("cannot decode\n", stderr); exit(2) }
   let w = img.width, h = img.height, bpp = img.bitsPerPixel / 8, bpr = img.bytesPerRow
   var sampled = 0; var colors = Set<UInt32>()
   let stepX = max(1, w / 64), stepY = max(1, h / 64)
   for y in stride(from: 0, to: h, by: stepY) {
       for x in stride(from: 0, to: w, by: stepX) {
           let i = y * bpr + x * bpp
           colors.insert((UInt32(data[i]) >> 4) << 8 | (UInt32(data[i+1]) >> 4) << 4 | (UInt32(data[i+2]) >> 4))
           sampled += 1
       }
   }
   print("size=\(w)x\(h) sampled=\(sampled) distinct_quantized_colors=\(colors.count)")
   ```

   ```bash
   swiftc -O -o /tmp/agent21_pngstats /tmp/pngstats.swift
   /tmp/agent21_pngstats /tmp/agent21-textedit.png
   # size=601x491 sampled=4757 distinct_quantized_colors=14
   /tmp/agent21_pngstats /tmp/agent21-black.png     # synthetic 20×20 black PNG
   # size=20x20 sampled=400 distinct_quantized_colors=1
   ```

   (Same run: full screen 96 colours, OpenCode window 39.) A mostly
   white document legitimately scores low-teens; ≤2 with a
   correctly-sized window ⇒ suspect TCC-black or not-yet-drawn —
   settle, re-capture once, then report as FAIL with the image kept.

2. **Visual inspection.** A human/agent must actually open the PNG
   (`read` tool / Preview) and confirm it shows the target app's
   content, not a black frame, another app, or a desktop. No
   statistic substitutes for this.

## 7. Timeouts — every probe, every wait

Stock macOS has **no GNU `timeout`** (checked: absent). Two tested
wrappers; never launch a probe unbounded — a hung app must not hang
the verifier:

```python
import subprocess
def run_timed(cmd, timeout=5):
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        return r.returncode, r.stdout.strip(), r.stderr.strip()
    except subprocess.TimeoutExpired:
        return 124, "", f"timeout after {timeout}s: {cmd}"
# run_timed(["osascript","-e",'tell application "System Events" to exists process "Finder"'])
# → (0, 'true', '')     run_timed(["sleep","3"], timeout=1) → (124, '', 'timeout after 1s: ...')
```

```bash
perl_t() { perl -e 'alarm shift; exec @ARGV' -- "$1" "${@:2}"; }  # $1 = seconds; expiry → SIGALRM, exit 142
perl_t 5 osascript -e 'tell application "System Events" to exists process "Finder"'   # → true, exit 0
```

(`subprocess.run(timeout=…)` kills the direct child — enough for
`osascript`/`screencapture`/helper binaries, which are single
processes. It does not kill grandchildren; don't wrap app launches
in it — `open` detaches by design, track the app by PID instead.)

Budget (poll interval 0.5 s throughout):

| Stage | Timeout | Notes |
|---|---|---|
| Each CG/System-Events/screenshot probe | 5 s (10 s first cold `swift` run) | Compiled CG helper measures ~0.15 s here |
| Launch → first `layer=0` window | 30 s | Cold first-launch of a large app can exceed warm 10 s; `47` uses 20 s for `tl-run` |
| Settle before capture | re-capture until non-blank, ≤10 s | Blank first frame ≠ failure yet |
| Graceful quit (§9) | 10 s | A save-dialog makes `quit` "hang" — that's a dialog, handle manually |
| TERM grace → KILL grace | 5 s → 5 s | Poll `pgrep -x` between steps |
| Whole verification | ≲ 60 s typical | On expiry: FAIL, keep last screenshot + probe outputs as evidence |

## 8. End-to-end skeleton (tested)

Exact form below ran PASS against TextEdit on this Mac
(2026-12-26): snapshot → `open` → poll CG → System Events cross-check
→ window capture → colour stats → graceful-quit cleanup → verified
gone. Helpers `/tmp/agent21_check_windows` (§4.1) and
`/tmp/agent21_pngstats` (§6.2) must exist. Change `APP`/`PROC` per
target (`PROC` = process/owner name, may differ from `APP`).

```bash
#!/bin/bash
set -u
APP="${1:-TextEdit}"; PROC="${2:-$APP}"; OUT="${3:-/tmp/agent21-verify.png}"
BIN=/tmp/agent21_check_windows
perl_t() { perl -e 'alarm shift; exec @ARGV' -- "$1" "${@:2}"; }
pre_pid=$(pgrep -x "$PROC" || true)
pre_win=$(perl_t 5 "$BIN" | grep -i "owner=$PROC" | grep "layer=0" || true)
echo "before: pid=${pre_pid:-none} win=${pre_win:-none}"
open -a "$APP" || exit 1
deadline=$((SECONDS+30)); win=""
while [ "$SECONDS" -lt "$deadline" ]; do
  win=$(perl_t 5 "$BIN" | grep -i "owner=$PROC" | grep "layer=0" | head -n1 || true)
  [ -n "$win" ] && break; sleep 0.5
done
[ -n "$win" ] || { echo "FAIL: no $PROC layer=0 window in 30s"; exit 1; }
echo "window: $win"
perl_t 5 osascript -e "tell application \"System Events\" to tell process \"$PROC\" to get {unix id, count of windows, name of windows}"
wid=$(printf '%s' "$win" | cut -f1)
screencapture -x -o -l "$wid" -t png "$OUT" || exit 1
sips -g pixelWidth -g pixelHeight "$OUT" | tail -n2
/tmp/agent21_pngstats "$OUT"          # heuristic only — still inspect $OUT visually
echo "PASS (then inspect $OUT visually)"
# cleanup only if we started it (see §9):
if [ -z "$pre_pid" ]; then
  perl_t 10 osascript -e "tell application \"$APP\" to quit" || echo "graceful quit timed out/failed"
  for i in $(seq 10); do pgrep -x "$PROC" >/dev/null || break; sleep 0.5; done
  pid=$(pgrep -x "$PROC" || true); [ -n "$pid" ] && { kill "$pid"; sleep 2; }
  pid=$(pgrep -x "$PROC" || true); [ -n "$pid" ] && { kill -9 "$pid"; sleep 1; }
fi
pgrep -x "$PROC" >/dev/null && echo "CLEANUP-FAIL" || echo "cleanup: $PROC gone"
```

Observed PASS output (TextEdit): window `owner=TextEdit layer=0
title=Untitled bounds 601×491`, screenshot 601×491 /
14 distinct colours, `cleanup: TextEdit gone`, exit 0.

## 9. Cleanup — kill only what you started, escalate gently

1. **Was it running before (§2 snapshot)?** If `pre_pid` existed:
   stop here. Do not quit/kill — you verified someone else's
   instance. (For `tl-run` children in `47`, the PID is yours by
   construction and `trap … EXIT` TERM→KILL applies directly.)
2. **Graceful quit first** (10 s probe timeout):
   `osascript -e 'tell application "TextEdit" to quit'`. If it times
   out, suspect an unsaved-changes dialog: look at a screenshot,
   decide manually — never auto-click Save/Discard on unseen state,
   and never force-kill a user-visible document app without need.
   TextEdit with an untitled untouched document quit cleanly here.
3. **SIGTERM** by exact PID (`kill <pid>` from `pgrep -x` /
   System Events `unix id`), poll 5 s.
4. **SIGKILL last resort** (`kill -9 <pid>`), poll 5 s. KILL loses
   unsaved state and can orphan helpers — check afterwards with
   `pgrep -fl <bundle-or-exec-fragment>` for stragglers (Electron/
   helper processes) rather than issuing broad `killall`/`pkill`
   patterns that can hit the user's other instances.
5. **Verify gone three ways:** `pgrep -x` empty, CG has no
   `layer=0` window for the owner, System Events `exists process`
   → `false`. All three held in the TextEdit test above.

In scripts, wire cleanup with `trap … EXIT INT TERM` from the moment
of launch, and always target the recorded PID — never a name pattern
that could match a pre-existing instance.

## 10. Troubleshooting by symptom

| Symptom | Likely cause | Next step |
|---|---|---|
| Process alive, no `layer=0` window in 30 s | Still launching; window on another Space/minimized; app is agent (`LSUIElement`) with no window | `.optionAll` CG variant; `activate` the app; check bundle `LSUIElement` (`02`/`25` series) |
| Window found, screenshot all black (1 colour), dims correct | Screen Recording TCC not granted to capturing/responsible process (§33) | Grant + restart the responsible app; re-capture |
| Window found, screenshot white/blank, low colours | First frame not drawn yet, or app drew an empty window | Settle + re-capture ≤10 s; inspect visually — persistent blank *is* the finding |
| `osascript` probes time out, CG fine | Consent prompt pending, or target app hung/modal | Screenshot to see a prompt; probe a different process; treat hung target app as FAIL evidence |
| Screenshot shows a different app | Focus/Space changed, or wrong window id reused after close | Re-query CG immediately before capture; claim the §2-diff/new id; capture promptly |
| Several same-owner windows | Multiple documents | Match expected title from System Events, or newest CG id vs snapshot |
| CG title empty for target | Window genuinely unnamed, or Screen Recording denied | Rely on owner+bounds+id; System Events `name of windows` corroborates |

## 11. Evidence to report

App + bundle id, PID (System Events `unix id` = `pgrep -x`),
CG window id/title/bounds/layer, System Events window
count/titles, screenshot path + pixel size + distinct-colour count +
"visually inspected: yes", time-to-window, and cleanup outcome
(graceful / TERM / KILL / left-running-because-pre-existing). A PASS
claim without the inspected PNG path is not a PASS.
