# Neo98 on Amdora tl — verifiable milestones M0–M3 (agent 18)

Host: Intel x86_64, macOS 15.8.5 (24H350). Translator: `TranslationLayer/tl-run`
(x86_64). Guest under test: Neo98 **0.2.36** (`release.json`: `macos-arm64`),
sourced from `~/Downloads/Neo98.dmg` (30 MB, UDZO, present on this machine —
**no build step was needed**; `/tmp/neo98/build` and `/tmp/brew-arm` contain no
Neo98 binary). DMG was mounted read-only at `/tmp/neo98-a18/mnt` for the tests
below and detached afterwards; re-mount commands are in §5.

| Fact | Value |
|---|---|
| Main executable | `Neo98.app/Contents/MacOS/Neo98`, thin arm64 Mach-O, 20,605,968 bytes |
| Entry | `LC_MAIN`, entryoff `0x1a00` → preferred `0x100001a00` (tl-info agrees) |
| Segments | `__TEXT 0x100000000+0x838000`, `__DATA_CONST +0x1b4000`, `__DATA +0x1ce4000` (10.9 MB `__bss`+`__common`), `__LINKEDIT` |
| Initializers | `__init_offsets` (`__TEXT`, 0x1c0 B = **112** uint32 offsets); no `__mod_init_func` pointers section. tl enumerates dep inits + these = **114 total** (`TL_DEBUG_INITS`) |
| Guest deps (`@rpath`, `LC_RPATH=@executable_path/../Frameworks`) | `libunicorn.2.dylib` (1.1 MB), `libSDL2-2.0.0.dylib` (558 KB) — both arm64, interpreted as guest code by tl. Also in bundle but *not* in `LC_LOAD_DYLIB`: `libSDL3.dylib`, `libdosbox-pure.dylib` (presumably `dlopen`ed) |
| System deps | Cocoa/AppKit/Foundation/Metal/QuartzCore/CoreGraphics/CoreFoundation/CoreServices/UniformTypeIdentifiers/CoreWLAN/CoreLocation/IOKit/AVFoundation/CoreMedia/CoreVideo/**Hypervisor**/libobjc/libc++/libSystem/libz |
| Imports | 3,588 lines (`tl-list-imports`); tl bind report: 2,079 guest-resolved, 705 host-resolved, 9 stubbed (all `hv_vcpu_*`, see §2) |
| ObjC surface | `__objc_classlist` 0x88 B (17 guest classes), heavy `objc_msgSend` use. tl limitation (README): messages to *guest-defined* classes return nil — relevant from M1 on, not yet at M0 |
| Win98 assets | **None.** Bounded search (`~` depth 4, `~/Downloads`, `~/Documents`): only FreeBSD-15.2-bootonly.iso, Alpine-virt iso, and `~/.Trash/install80.iso` (= OpenBSD 8.0). No `WIN98*`, no `~/Neo98/` install dir. README requirement: full Win98 **SE** CD image + product key |

Baseline precedent (already verified by others, not re-run here — it blocks in
`[app run]`): arm64 `MiniApp.app` window under tl, screenshot
`~/Desktop/MiniApp-arm64-auf-Intel.png` (1.27 MB). That workflow — launch via
`tl-run <bundle>`, `screencapture -x` — is the template for M1.

---

## 1. Milestone definitions (pass = observable evidence, not "it didn't crash yet")

### M0 — Loader + initializers (no fatal before guest `main` steady state)
**Pass criteria (all required):**
1. `tl-info` exits 0 and reports `entry: 0x100001a00` matching `LC_MAIN` entryoff.
2. `tl-run` with `TL_TRACE_IMPORTS=1 TL_DEBUG_INITS=1` prints `ninits=114`,
   `DEBUG dep binds ok=1` for every dep phase, and **no** `initializer … failed`
   line (tl aborts M0 itself with rc 126 if any initializer fails — `src/main.c:174`).
3. Guest reaches its own early `main` code (host-call trace: `getenv`/`dlopen`/
   `TransformProcessType`/`sharedApplication` …) without a tl fatal
   (unsupported instruction / memory fault / bad jump — taxonomy §4).
4. Process either exits cleanly, blocks in its event loop, or — worst case —
   dies by a *guest-initiated* call whose meaning must be classified (§2).

**Fail:** any tl fatal before (3), or initializer failure.

### M1 — First Neo98 window (setup assistant or splash)
**Pass criteria (all required):**
1. `tl-run Neo98.app` still alive ≥10 s after first window expected
   (log-marker based, not wall-clock alone — see timing caveat §2).
2. `screencapture -x` screenshot **shows a Neo98-owned window** (setup
   assistant asking for CD image + product key, per `docs/images/setup.png`
   in `/tmp/neo98`, or a splash). An `NSAlert` modal does **not** count.
3. Screenshot corroborated by process state (alive at capture time) — on this
   shared desktop, prefer also a `CGWindowList`/`osascript` window-title dump.

### M2 — Setup assistant interactive (choose CD image)
**Pass:** from M1 window, activating the CD-image chooser opens the macOS
`NSOpenPanel` file dialog; selecting/cancelling behaves sanely (no tl fatal,
dialog dismisses, assistant still alive). Requires only M1 + a local FS —
**no Win98 ISO needed to pass M2**, only to proceed past it.

### M3 — A Win98 program runs (Notepad)
**Pass:** with a user-supplied Win98 SE ISO + product key, the assistant
completes setup (~20 min per README; `~/Neo98/C` created) and Notepad
(`C:\WINDOWS\NOTEPAD.EXE` from the ISO) opens, accepts typed text, screenshot
shows the Notepad window. **Blocked until assets exist** (§3).

---

## 2. M0 test result — **FAIL (guest abort), loader+inits PASS**

Binary found, so M0 was actually executed twice (Python `subprocess`,
`timeout=60`; macOS has no `timeout` cmd). Identical argv+env both runs:
`TL_TRACE_IMPORTS=1 TL_DEBUG_INITS=1 tl-run /tmp/neo98-a18/mnt/Neo98.app`.
Full logs: `/tmp/neo98-a18/m0.stderr` (2,960 lines), `m1.stderr` (3,321 lines).

| | Run 1 | Run 2 (screenshot polling) |
|---|---|---|
| Outcome | **rc = −6 (SIGABRT) at 17.9 s** | **Timeout at 60 s** (killed, rc −9), still in dep-bind phase |
| stdout | empty | empty |
| Reached | guest `main` → `NSAlert` → `abort()` | had not reached `main` |

Run variance is real and large: run 2 was slowed ~3–4× (this machine is shared
with parallel agents — e.g. a `tl-run loop_simd.arm64` at ~95 % CPU was live —
plus `screencapture` load). **Wall-clock is not a milestone signal for this
20 MB binary + interpreted SDL2/Unicorn guests; use log markers / step budgets.**

### What passed (evidence)
- `tl-info` rc 0; entry `0x100001a00` ✓. `tl-list-imports` rc 0, 3,588 imports.
- Exports registered: main 6,536; `libunicorn` +1,889; `libSDL2` +837;
  (libz +104, see warning below) → 9,366 guest syms. All dep binds `ok=1`.
- `DEBUG slide=0x91d9000 actual=0x1091d9000 prefbase=0x100000000 ninits=114`,
  `init[0..113]` enumerated (dep-first, then main's 112 `__init_offsets`).
  No `initializer … failed` → **all 114 initializers ran without tl fatal**,
  and control reached `LC_MAIN` entry.
- Guest `main` AppKit bring-up executed on the host: `TransformProcessType`,
  `msgSend sharedApplication / setActivationPolicy: / finishLaunching /
  activateIgnoringOtherApps:` — host-class ObjC marshaling works here
  (same mechanism as MiniApp).

### First fatal (run 1, verbatim tail; `m0.stderr:2955-2959`)
```
tl-run: msgSend setAlertStyle: recv=0x7fa527c04d40 …
tl-run: msgSend setMessageText: recv=… 
tl-run: msgSend stringWithCString:encoding: recv=0x7ff84400cd38 …
tl-run: msgSend setInformativeText: recv=…
tl-run: msgSend runModal recv=0x7fa527c04d40 …
tl-run: call abort(0,…) -> ret 0x10bb267f4
```
Process died SIGABRT (`.ips`: `EXC_CRASH/SIGABRT`, `abort() called`, tl-run).
Preceded by guest `getenv`×2, `dlopen`×8 (all returning the same guest-space
value `0x10bae18b0` — repeated identical returns suggest failures marshaled
oddly; **worth a tl look**, possibly NULL-handle handling), `getuid/getpwuid`,
`snprintf`-built path + `dlopen`.

**Classification: `GUEST-ABORT`** (taxonomy §4) — *not* loader, *not* init,
*not* unresolved-symbol, *not* unsupported-instruction. The guest itself
decided to show a modal `NSAlert`, the modal returned (immediately — no click
trace needed; likely returned without an event-loop pump under tl), and the
guest called `abort()`. tl's `msgSend` trace does **not** print string
arguments, so the alert text is **not decoded** — hypothesis only: the guest
probed a platform capability Intel lacks (plainly candidates: Hypervisor —
9 `hv_vcpu_get/set_*` imports are `unresolved … stub returning 0`, while
`hv_vm_create` etc. resolve to the x86_64 Hypervisor slice that will fail at
runtime on Intel; SDL video/Metal init; entitlement checks). `strings` on the
binary contains e.g. *“the host binary lacks the entitlement
com.apple.security.hypervisor”* and *“…could not be created
(Hypervisor.framework needs the entitlement …)”* — consistent, not proof.
Follow-up: decode `setMessageText:` argument (add arg printing to tl's
msgSend trace, or `TL_TRACE=1` narrow run) before fixing anything.

### Loader warnings spotted (not the first fatal)
- **libz mis-resolution (nondeterministic!):** `/usr/lib/libz.1.dylib` doesn't
  exist as a file (dyld cache), so tl's recursive basename search
  (`loader.c:497`, depth 6 from bundle root) loaded
  `/Applications/Linphone.app/Contents/Frameworks/libz.1.2.13.dylib` (fat
  x86_64+arm64) as a *guest* dep. Harmless here (binds ok) but host-dependent
  and wrong in principle — integrator must not rely on it; tl should prefer
  host resolution for `/usr/lib/*`.
- 9 Hypervisor stubs returning 0 (above). On Intel these can never succeed;
  Neo98's FEX/hypervisor path likely treats that as fatal — expected hard
  blocker for the *emulation core*, possibly bypassable if Unicorn fallback exists.

## 3. M1 / M2 / M3 results

### M1 — **FAIL / not observed**
Run 2 took 20 full-screen `screencapture -x` shots (t≈9–60 s,
`/tmp/neo98-a18/m1-t*.png`); inspected shots show only the host desktop
(OpenCode, Firefox) — **no Neo98 window in any shot**, and run 2 never reached
the alert. Run 1 proves only a transient `NSAlert` *modal* (dismissed
programmatically before abort) — that is **not** the setup assistant/splash,
and it was never pixel-captured. Caveat: this is a live shared desktop (other
apps foreground themselves mid-run), so screenshots alone are weak evidence;
redo M1 with log-marker-triggered capture + window-list dump (§5).

### M2 — **BLOCKED** (needs M1). The file dialog itself needs no ISO.

### M3 — **BLOCKED (assets absent)**
No Win98 SE ISO and no product key on this machine (§0 search); `~/Neo98/`
does not exist; guest died before creating any install/log dirs. Even with
M0–M2 fixed, M3 additionally needs the user's ISO+key and ~20 min setup.
Do not substitute the FreeBSD/OpenBSD ISOs found on disk.

---

## 4. Crash-signature taxonomy (use these IDs in all agent reports)

| ID | Signature (grep in stderr) | Exit | Meaning / owner |
|---|---|---|---|
| `LDR-OPEN` | `cannot open … No such file` / `failed to load … as arm64 Mach-O` | 126 | Path/bundle/exec-name resolution (`main.c:resolve_app_path`). Integrator: fix path |
| `LDR-MAP` | `mmap segment … failed` | 126 | Segment mapping (`loader.c:270`) |
| `BIND-UNRES` | `unresolved import _X -> stub returning 0` | — (non-fatal at bind) | Symbol bound to stub; **fatal only if guest branches on its result**. List every such symbol; classify by subsystem (`hv_*` = Intel-impossible) |
| `BIND-DEP` | `DEBUG dep install=… cand=(null)` or wrong `cand=` | — | Guest dep not found / wrongly found (libz/Linphone case). Loader owner |
| `INIT-FAIL` | `initializer %#llx failed (rc=…)` | 126/neg | A `__init_offsets`/`__mod_init_func`/dep init crashed or returned with pc≠0 (`main.c:174`). Owner: interpreter/hostcall for init's callees |
| `UNSUP-INSN` | `unsupported instruction %08x at pc=…` / `unsupported FP/SIMD …` / `BRK/HLT at pc=` | 126 | Decoder gap (`interp.c:1128-1132`). Owner: interpreter |
| `MEM-FAULT` | `guest memory fault reading/writing … at pc=` | 139 | Bad guest address (`interp.c:774`). Owner: loader (mapping/reloc) or guest bug |
| `BAD-JUMP` | `pc=… is not in guest memory (bad jump / unsupported host callback) … nearest_import=` | neg | Return/callback into void (classic guest-defined ObjC class case). Owner: hostcall/ObjC bridging |
| `HOSTCALL` | `call <fn>(…) -> ret …` then hang/crash; `unimplemented svc …` | varies | Marshaling bug for that host fn. Owner: `hostcall.c` |
| `GUEST-ABORT` | `msgSend runModal …` / `call abort(` / guest `exit(` with alert | SIGABRT (signal 6) | **Guest chose to die** — platform/resource check failed inside guest. Decode alert text first; owner: capability gap (e.g. Hypervisor), not tl crash |
| `TIMEOUT` | subprocess `TimeoutExpired`, no fatal line | killed | Still loading/interpreting (expected slow: guest SDL2+Unicorn interpreted). Distinguish "slow" from "hung" via `TL_MAX_STEPS` or trace-tail progress |
| `STEP-CAP` | `TL_MAX_STEPS exceeded at pc=` | 124 | Budget exhausted — use as deterministic progress probe |

Rule: report `ID + first fatal line + rc + elapsed + log file`. “It crashed”
without the verbatim first-fatal line is not a classification.

## 5. Exact integrator sequence (binary already on disk; no agent-01/02 output needed)

```sh
TL="/Users/lucy/Documents/Default Project/TranslationLayer/tl-run"
TLINFO="$(dirname "$TL")/tl-info"
mkdir -p /tmp/neo98-a18/mnt
hdiutil attach -nobrowse -readonly -mountpoint /tmp/neo98-a18/mnt ~/Downloads/Neo98.dmg
APP=/tmp/neo98-a18/mnt/Neo98.app
"$TLINFO" "$APP/Contents/MacOS/Neo98" > /tmp/neo98-a18/tl-info.txt 2>&1   # M0 step 1

# M0 (subprocess timeout — macOS has no `timeout` command):
python3 - <<'PY'
import subprocess, os, time
env=dict(os.environ, TL_TRACE_IMPORTS="1", TL_DEBUG_INITS="1")
env.pop("TL_MAX_STEPS", None)
t0=time.time()
try:
    p=subprocess.run(["/Users/lucy/Documents/Default Project/TranslationLayer/tl-run",
                      "/tmp/neo98-a18/mnt/Neo98.app"], env=env,
                     stdout=open("/tmp/neo98-a18/m0.stdout","wb"),
                     stderr=open("/tmp/neo98-a18/m0.stderr","wb"), timeout=60)
    print("rc", p.returncode, "elapsed", round(time.time()-t0,1))
except subprocess.TimeoutExpired:
    print("TIMEOUT 60s")
PY
grep -E "ninits=|dep binds|initializer .* failed|unsupported|fault|runModal|call abort|unresolved" /tmp/neo98-a18/m0.stderr | tail -n 30
tail -n 5 /tmp/neo98-a18/m0.stderr

# M1 (only after M0 passes): launch in background, capture on log marker,
# verify with window list + screencapture; keep desktop clear/foreground Neo98:
#   TL_TRACE_IMPORTS=1 TL_DEBUG_INITS=1 "$TL" "$APP" 2>/tmp/neo98-a18/m1.stderr &
#   poll m1.stderr for "runModal" WITHOUT following abort -> screenshot that
#   window immediately; then `osascript -e 'tell app "System Events" to get name of every process'`
#   and a CGWindowList dump; finally: screencapture -x /tmp/neo98-a18/m1.png

hdiutil detach /tmp/neo98-a18/mnt
```

If agent 01's DMG / agent 02's build ever supersedes `~/Downloads/Neo98.dmg`,
point `APP` at the new bundle and re-run from `tl-info` — nothing else changes.

## 6. Bottom line for the integrator

- **M0: loader+inits PASS, milestone FAIL** — first fatal is `GUEST-ABORT`
  after an undisplayed-text `NSAlert`, ~18 s (best case) into run 1.
  Next step is decoding that alert text, then closing the capability gap it
  names (Hypervisor `hv_vcpu_*` stubs are the prime suspect).
- **M1: FAIL/not observed** (20 screenshots, no Neo98 window; alert ≠ assistant).
- **M2: BLOCKED** on M1. **M3: BLOCKED** on M1 + missing Win98 SE ISO/key.
- Fix-or-flag before retrying: libz wrong-dep resolution, `dlopen` repeated
  identical guest-space returns, msgSend trace printing string args.
