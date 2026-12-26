# 20 — Integration plan: Neo98 (arm64) running under Amdora `tl` on Intel

| | |
|---|---|
| Agent | 20 — integration plan, `agents-neo98` series |
| Owns | Route decision, milestone ladder M0–M5 to "setup window → Explorer/Notepad", prioritized `tl` patch list tied to existing specs, non-goals/honesty clause. No code in this doc. |
| Host / guest | Intel x86_64, macOS 15.8.5 (24H350); guest = Neo98 **v0.2.36** release DMG (pinned §3), plain arm64 subtype 0 |
| Sibling evidence read | `agents-neo98/` **present at writing:** 01 (release DMG, empirical), 02 (build audit), 03 (FEX), 04 (Unicorn), 05 (SDL2), 06 (GUI/ObjC), 07 (Mach-O deps), 08 (JIT memory), 09 (threads/fibers/signals), 10 (Win98 assets), 12 (QEMU deps), 13 (runtime tools), 14 (codesign/arm64e), 16 (renderer), 17 (filesystem/bundle), 18 (milestones M0–M3), 19 (cross-build). **Missing at writing:** 11, 15 — re-check their arrival at M0 execution; nothing below depends on them. Own bounded `tl-run`s of the pinned DMG in `/tmp/neo98-a20` (§2) corroborate 01/18. |
| `tl` baseline | Split tree `src/{loader,hostcall,interp,memory,main}.c` as of 2026-12-26 (still being edited by sibling work — guest `dlopen` landed mid-audit; line numbers drift, names do not). Conventions per `agents-next/50` + `agents-app/49`: `make test` green entry+exit, external watchdog (macOS has no `timeout(1)` here — perl alarm or kill-loop), `TL_TRACE_IMPORTS=1` in logs, step counts recorded per gate, loud failure over silent stubs. |

**Decision in one paragraph:** run the **release DMG binary (Route A) forced onto
the Unicorn backend (Route C configuration)** — `NEO98_CPU=unicorn
SDL_VIDEODRIVER=dummy NEO98_GPU=none` — from an R0-repackaged bundle copy
(toolkit + `release.json` removed, 13-R0), with a pre-provisioned Win98 machine
for the program milestones. FEX is dead under `tl` on three independent grounds
(03); the Linux direct-execution backend cannot be ported to Darwin (Route D,
04 §5); a cross-build (Route B) is feasible (19) but buys nothing the env switch
doesn't already give, so it is held as a triggered fallback (§1.3). The critical
path is not the loader (01: it works) — it is, in order: one initializer spin
(a20 empirical), guest-ObjC/GCD/blocks for the setup window (35/36/37), exec
re-entry (41), and two small Unicorn-engine fixes (NZCV, setjmp shadow) before
any Win98 code can run correctly.

---

## 1. Route decision

### 1.1 The four routes against the evidence

| Route | What it is | Evidence | Verdict |
|---|---|---|---|
| **A. Release DMG arm64 app under `tl`** | Pinned `Neo98.dmg`, extract `Neo98.app`, `tl-run Neo98.app` | 01: loader handles main + deps today (fmt6/16K chained fixups, exports trie, `@rpath` guest deps, TLS, 114 inits); empirically reaches SDL/NSApp startup. 14: plain arm64, signing/entitlements/minos irrelevant to `tl`. 18: no build needed (DMG on machine). a20 (this agent, current tree): guest `dlopen` of `libSDL3.dylib` now succeeds (1271 syms) — 01's first wall has fallen since their run. | **Artifact: YES.** Zero build, upstream-tested binary, reproducible pin. |
| **B. Cross-built arm64 app under `tl`** | `python3 neo98.py app` cross-targeted arm64 from this Intel host | 19: feasible without rewrite (wrapper `clang -arch arm64`, GHCR arm64 SDL bottles relocated to short prefix, FEX needs `-DCMAKE_SYSTEM_PROCESSOR=arm64`, DOSBox hardcoded `/usr/bin/clang++`). 02: build graph audited. Gains over A: symbols, trims (`NEO98_WITH_FEX=0`, no DOSBox/media/hypervisor objects), `-O2` fast build of *this* checkout (`d8a5ab0`) vs release `ffd17b6`. Costs: days of build surgery, hours of compile, an untested-by-upstream variant as the gate fixture. | **Fallback, triggered (§1.3).** Not primary: the env switch already bypasses FEX *execution*; B's only unique value is removing FEX *static initializers* and gaining symbols. |
| **C. Unicorn-only backend under `tl`** | Neo98 forced to `X86::CpuBackend::Unicorn` for all 32-bit code | 04: `NEO98_CPU=unicorn` is a supported runtime switch (`src/x86_cpu.cpp:181-183`); fresh runs need **no rebuild**; 16-bit already requires Unicorn on macOS (04 §2, dual-engine avoided); Unicorn softmmu has **no signal-handler fight** with `tl` (04 §3.2) and W^X accidents favour it (04 §3.1). One leak: saved-state restore hardcodes FEX (`x86_state_machine.cpp:963`) — states are a non-goal (§6). 03: FEX cannot work under `tl` in any shipped configuration (native exec impossible; fault-driven memory model never fires with no-op `mprotect`; NZCV zeroed). | **Configuration: YES — primary.** On the Route-A binary this costs one env var. |
| **D. Native macOS-Intel port of the Linux backend** | Port `tools/host_native_cpu.cpp` (direct compat-mode execution) to Darwin x86_64 | `host_native_cpu.cpp:8-10` hard-errors off Linux (`#error`); mechanisms are `SYS_modify_ldt` segments, `arch_prctl` CPUID-faulting, `PR_SET_TSC`, ptrace `PTRACE_SYSEMU` child, `/proc/self/exe` — none exist on Darwin (no LDT in long mode beyond FS/GS, no SUD, no 32-bit processes since Catalina). 04 §5: only the ptrace mode is even conceivable, viability unverified. | **Rejected as specified.** Note the viable variant **D′** (build Neo98 natively x86_64-macOS on Unicorn: portable C++ + `fiber_x86_64.S` + x86_64 SDL/AppKit; hypervisor objects stubbed out) bypasses `tl` entirely and is the only route to interactive speed — documented here as the strategic fallback if the `tl` route's measured walls (§4) prove the honest-failure clause, but it is a Neo98 port, not this plan's deliverable. |

### 1.2 Primary route (stated once, precisely)

> **A+C:** pinned release DMG app (v0.2.36, §3), R0-repackaged copy (13-R0),
> launched as
> `HOME=<scratch> NEO98_CPU=unicorn SDL_VIDEODRIVER=dummy SDL_AUDIODRIVER=dummy
> NEO98_GPU=none NEO98_NO_DIRECT3D=1 ./tl-run <bundle>`
> (16 §3 minimal config; add `NEO98_TRACE_CPU=1` until every `CreateCpu` logs
> `engine=unicorn`, 04 §6). SDL presentation strategy starts **guest SDL**
> (dlopen now works, a20) with **host-SDL routing (05 Stages 1–2) as the M0/M5
> gate-triggered alternative** (§4 M0, patch P15). Win98 machine is
> **pre-provisioned host-side** for M3+ (12/13: QEMU install is a host-child
> concern, never a `tl` guest); in-guest ISO install via the R0 native-tool
> path is an M2 stretch gate, not the M3 entry dependency.

### 1.3 Route-B triggers (build instead of DMG if any fires)

1. M0 triage (§4) proves the initializer spin lives in **FEXCore static
   initializers** (present in the release binary even with `NEO98_CPU=unicorn`)
   and cannot be fixed `tl`-side in ≤ patch P5 size → rebuild with
   `NEO98_WITH_FEX=0` (19 recipe; accept the 04 §1.4 one-line state patch in the
   same build, harmless with states deferred).
2. Release-binary symbols prove insufficient to diagnose an M1–M3 hang after
   one triage round (stripped `-S -x`, 01 §4) → Route B debug build (`FLAGS`
   `-O1 -g` sanitizer-free variant per `native_app.py:25,455`).
3. Upstream ships a release whose import surface breaks the pinned expectations
   in 01 §4/§8 — re-pin is a new M0, not a silent swap.

---

## 2. Baseline (verified in source + live runs at writing)

| Area | State | Evidence |
|---|---|---|
| Loader (main + guest deps) | ✅ Works for this bundle | 01 §7/§8: thin arm64, `LC_MAIN` 0x1a00, fmt6/16K chained, exports 6536+1889+837 syms, `@rpath` deps found, 114 inits enumerated. Caps ample (64 snaps / 128 loaded / 512 inits; 07 §0). Quirk: recursive basename search followed DMG `Applications` symlink to an unrelated `/Applications/Linphone.app/.../libz` (01 §7) — fixture prep (§3) extracts a copy without that symlink. |
| Guest `dlopen` (SDL3, DOSBox) | ✅ Landed mid-audit (verify at M0) | `hostcall.c` dlopen/dlclose/dlerror/dlsym intercepts + `loader.c:guest_load_image_at_runtime`. a20 run: `dlopen(@loader_path/libSDL3.dylib) -> guest … handle=… syms=1271`. 01's run2 wall (8 host dlopens → arch fail → modal `NSAlert runModal` hang) predates the landing. |
| Initializers → `main` | ⚠️ **Spins (this agent, a20)** | Bounded run (dummy+unicorn+GPU=none, `NEO98_HOST_WIZARD=quit`): SDL3 loads, then >150M steps inside one initializer with **zero** subsequent host calls; `TL_MAX_STEPS` aborts: `initializer 0x… failed (rc=124)` after `TL_MAX_STEPS exceeded at pc=…`. stdout empty, no settings/log files created. Owner unknown (FEXCore ctors vs SDL3 inits vs guest-classlist walk) — M0 triage item #1. (01 run1's SIGABRT at 3M steps is the same region under a per-call budget.) |
| Imports resolution | ⚠️ Mostly works, stubs silent | 01 run2: 705 host + 2079 guest resolved, 9 unresolved all `hv_vcpu_*` → stub-0 (dangerous: `0 == HV_SUCCESS`, 01 §9.5). a20 run adds 51 stubbed GameController/Haptics **data** symbols from SDL3 (`_GCInput*`, `_CHHaptic*` → 0/nil; benign iff SDL treats absent GC as no-controller — verify, patch P19 class). Strong-import stubbing remains silent-success by default (`hostcall.c` `host_stub`) — M0 acceptance greps it to the known-benign list only. |
| Guest ObjC classes | ❌ Return nil | `try_msgsend`: receiver `isa` in guest regions → nil (`hostcall.c:278-282`). Neo98 main defines ~17 guest classes (01 §4: `__objc_classlist` 136 B; 06 §5 inventory: `NEO98Assistant`, `NEO98MenuTarget`, seamless `NEO98GuestWindow/View`, …); SDL3 defines many more. Host-class messaging works (MiniApp precedent, 01 run2 `sharedApplication`/`NSAlert`). |
| Host→guest callbacks | ❌ No trampolines | No mirror-class registration, no IMP trampolines (agents-app/08 design only). Host dispatch into a guest IMP = arm64 bytes executed as x86_64 (06 §4.2). |
| Blocks / GCD | ❌ Blind-forwarded | `_Block_copy`/`dispatch_async` fall through generic host call (06; README "not yet"). Load-bearing sites: `dispatch_async(main_queue, ^{…})` in `RunAssistant` (`host_setup.mm:918`), NSTask `terminationHandler` block (`host_setup.mm:685`), `HostMenu` observer block (`host_menu.mm:599`). |
| Bundle identity (`_NSGetExecutablePath`, `_dyld_*`) | ❌ Fakes dead | Stored name keeps one leading `_`; dispatch compares stripped name → never fires; host answers `…/tl-run` (17 P0, probe-verified; agents-next/41 §1.2). Kills bundle-relative toolkit/script/resource resolution on the setup path; benign for an already-installed machine (HOME/CLI-derived paths, 17 §1). `proc_pidpath` fake works (no leading `_`). |
| Exec/spawn | ❌ No intercept | Guest `execv/execve/posix_spawn/fork` generic-forwarded (12 probed live: host-arch target works via fork-child; arm64 target → `EBADARCH`; direct main-process execve(host) *replaces `tl`*). Neo98 self-restart `execv(Executable())` at `neo98_host.cpp:1815,2499,6942` (13 rows #14/#15) is on the setup-exit and Win98-restart paths. Native children via host NSTask/subprocess work today (13). |
| Unicorn engine under `tl` | ⚠️ Designed OK, 2 predicted breaks | 04 §3: W^X accidental pass; no signal fight. Break #1: guest `sigsetjmp/siglongjmp` in TCG loop-exit vs host setjmp (04 §3.3). Break #2: `MRS/MSR NZCV` zeroed/ignored (04 §3.4; interp.c:110-118). Trap: patched-libunicorn `dlsym` miss → stub-0 → budget silently never fires (04 §3.6). |
| FEX engine under `tl` | ❌ Fatal (3×) | 03 verdict; 04 §4; 09 verdict table ("blocks 1st Win32 process"). Do not spend here beyond M0 spin triage. |
| Memory / prot | ⚠️ Presence-only registry | `Region{lo,hi}` no prot column; guest `mprotect` unconditional `return 0`; fetch ignores guest prot (08 table). Fine for Unicorn softmmu (04 §3.1); tag-overrun in TCG buffer silently corrupts instead of faulting (accepted bring-up risk, 04 §3.1). FEX `mach_vm_remap` aliasing mangled (08). |
| Threads / fibers | ✅ Fibers; ⚠️ edges | Guest fibers = interpreted asm, works (09). `std::thread` (DOS VM loop, DNS) crashes at start — host libc++ trampoline jumps to guest lambda (09). `pthread_key_*` unvirtualized → deferred crash at guest-thread exit via SDL (09; agents-next/07). `pthread_exit` host-exits bypassing drains (current `hostcall.c`). |
| Signals | ❌ Absent | No guest registry; `sigaction` forwards verbatim (guest handler VA installed host-side; delivery crashes). Neo98 registers `SIGUSR1/2/HUP` flag handlers (`neo98_host.cpp:3058-3060`) — harmless until delivered (09). `tl` reinstalls its fault handler per `run_interp` entry (interp.c:71-72) — any guest `SIGSEGV` registration clobbers it (08). |
| errno / TLS | ⚠️ First cuts | `_tlv_bootstrap` offset fix present; `___error` still returns host cell (no guest cell — agents-next/46). `guest_thread_entry` stack `munmap` without `remove_region_range` (stale-region hazard class, agents-next/50 R1 — re-verify `make test` at M0). |
| Renderer | ✅ Dummy path is pure C | 16: presentation = CPU pixels → `SDL_UpdateTexture`; dummy driver + software renderer avoids Cocoa/Metal entirely. `NEO98_GPU=none` skips Metal device/shader compile (16 §3). Cocoa SDL window today = guest-class fatal (16 §4.2). |

**Baseline verdict:** loader+binds+guest-dlopen are done; the next wall is the
a20 initializer spin, then the guest-ObjC/GCD tier for the setup window, then
the two Unicorn fixes. No milestone below borrows from a later one.

---

## 3. Fixture prep (M0 entry material; do once, pin, reuse)

1. **Pin the DMG:** `Neo98.dmg` v0.2.36, 31,293,879 B,
   sha256 `27961839980518306c6c8e68550894ae0eec01b33ff84639d32dceaa4aa7d990`
   (01 §1, verified vs upstream `SHA256SUMS`). Extract to scratch
   (`/tmp/neo98-a20/` pattern; never mount the project tree). Record
   `tl info` + `otool -L` closure in the M0 note (01 §4/§5 is the checklist:
   main 22 libs, Frameworks = SDL2/SDL3/Unicorn/dosbox-pure, all thin arm64).
2. **R0 repackaging (13-R0, zero `tl` code):** in *our extracted copy only*
   (keep a pristine twin for diffing): delete `Contents/Resources/toolkit/`
   and `Contents/Resources/release.json`. Effect: `Toolkit()` empty →
   `SetupPython()=/usr/bin/python3` (native), update machinery inactive
   (`Supported()==false`), brew PATH fallback active. **Caveat:** until the
   execPath fakes are fixed (P3), bundle-relative resolution already returns
   `tl-run`-relative paths (17 P0) — R0 + P3 together make the setup-tool
   resolution deterministic; verify with `Say()` log lines at M2.
3. **Machine provisioning (pick one, record which):**
   (a) *Pre-provisioned (M3 default):* on the Intel host,
   `/usr/bin/python3 tools/setup_win98.py --user --iso <user's Win98SE.iso>`
   with Intel-brew `qemu mtools cabextract tesseract` (absent at writing —
   `brew install` them; 12 verified none present) → machine folder with
   drive C:. ~20 min native QEMU-TCG (README). Alternative: copy an existing
   installation folder ("Use existing installation…", no ISO/key needed).
   (b) *In-guest (M2 stretch):* same ISO/key typed into the assistant; kids
   are native host processes via NSTask (13 rows #4–#12).
   The ISO + product key are the user's property: never committed, never
   logged (Neo98 itself never prints the key, `host_setup.h`).
4. **Scratch HOME** per run (`HOME=/tmp/neo98-a20/home` pattern): settings,
   logs (`~/Library/Logs/Neo98`), crash reports land there; `make test`
   green ×3 on the pinned host/tl build before M0 credit.

---

## 4. Milestone ladder M0–M5

Conventions (50/49): every gate records steps/wall/import-count from logs;
`NEO98_TRACE_CPU=1` must show `engine=unicorn` for every Win32 `CreateCpu`
(any `engine=fex` = leak: state-load or dual, 04 §1.2); bare signal death
(128+n, no `tl` diagnostic) is always failure, never pass.

### M0 — Loader + initializers reach guest `main` steady state

- **Entry:** §3.1–3.2 fixture; `tl info` exit 0, entry `0x100001a00`;
  `make test` green.
- **Needs (new):** initializer-spin triage (diagnostic, §5-P1). Assumes
  landed guest-dlopen (21) verified. SDL routing decision gate (below).
- **Acceptance:**
  ```sh
  HOME=$SCRATCH/home NEO98_CPU=unicorn SDL_VIDEODRIVER=dummy SDL_AUDIODRIVER=dummy \
    NEO98_GPU=none TL_DEBUG_INITS=1 TL_TRACE_IMPORTS=1 \
    ./tl-run <Neo98.app> --help        # exit 0, help text, no initializer-failed line
  ```
  plus bare launch reaching the assistant-construction log line
  (`NEO98 WIZARD shown settings=…`, host_setup.mm) or a classified block in
  `[NSApp run]`; `ninits=114`, `dep binds ok=1` ×deps, unresolved-import list
  ⊆ {9× `hv_vcpu_*`, GC/Haptics data syms} with each justified benign.
- **SDL gate:** if triage lands the spin in guest SDL3 initialization →
  adopt host-SDL Stage 1 (05 §7: exclude SDL from guest load + host-first
  `SDL_*` resolution, needs Intel-brew SDL present) as M0 exit work; guest-SDL
  dummy remains plan A only if SDL3 inits complete once the true spin owner
  is fixed.
- **Kill signature:** a20 signature persists after triage+one targeted fix —
  `TL_MAX_STEPS exceeded … initializer … failed (rc=124)` with zero host-call
  progress in 10⁸ steps; or SIGABRT inside inits (01 run1). Either → Route-B
  trigger §1.3.1 evaluation, stop.

### M1 — First window: the setup assistant is visible

- **Entry:** M0 pass; fresh HOME (no machine → assistant path is the first
  window by construction, `neo98_host.cpp:1798` → `RunAssistant`).
- **Needs:** guest-ObjC runtime MVP (35-A) sufficient for `NEO98Assistant` +
  AppKit view objects it builds; IMP trampolines/mirrors (app/08) for
  `NSApp`/`NSWindow` delegate callbacks; blocks L1+L2 (36) for the
  `dispatch_async(main_queue)` in `RunAssistant` (`host_setup.mm:918`);
  GCD mode-B main-queue pump inside host `[NSApp run]` (37 + app/19);
  `[NSApp run]` freeze/resume topology (app/15,16,19). Extended `try_msgsend`
  shapes per 16 §4.0 (Super2, >16 B FP-HFA returns e.g. `frame`/`bounds`,
  host-minted SELs) as hit — each as its own fixture, never blind-forward.
- **Acceptance:** screenshot (`screencapture -x`, 18-M1 template) shows the
  "Set up Neo98" window (ISO field, key field, folder prefilled `~/Neo98`,
  Install / Use existing installation…; cf. `docs/images/setup.png`);
  window-title dump corroborates; process alive ≥60 s at capture; **close
  button → `applicationShouldTerminate:` → interpreter resumes → exit 0**
  within 5 s (a window that closes by killing the process fails, app/49-M6
  doctrine). Relaunch ×3 identical.
- **Kill signature:** SIGSEGV/SIGILL inside host AppKit/libdispatch frames
  executing arm64 bytes (missing trampoline/block-proxy for the selector in
  the trace — name it, fixture it, or stop); or window built but never
  ordered front (`makeKeyAndOrderFront:` nil-chain) after the guest-class
  tier lands.

### M2 — Setup assistant interactive → machine handoff

- **Entry:** M1 pass; §3.2 R0 copy; (for tier-b) a prepared existing-install
  folder or ISO on disk.
- **Needs:** M1 stack + NSTask profile of blocks L3 (36: `terminationHandler`
  block, `host_setup.mm:685`) + execPath/`_dyld` fakes both-forms (41 §2,
  22 §3.1; 17-P0) + exec/spawn whitelist intercept (41 §5–8, 13-R1) +
  `opendir$INODE64` remap (50-N1.3) + errno minimum sync (46-min, P13).
- **Acceptance (tier-a core, required):** type ISO path + malformed key →
  validation message, no fatal; NSOpenPanel opens, select/cancel sane,
  assistant still alive (18-M2); drop-file `openURLs:` path sane.
  **(tier-b handoff, required):** "Use existing installation…" → native
  `/usr/bin/python3 win98_import.py` NSTask child runs host-side → log
  `existing … accepted` → `RunAssistant` success → guest `execv(self)`
  intercepted → fresh `tl` receives the machine (`NEO98 HOST app … machine=`
  log). **(tier-c stretch):** full ISO Install completes in-guest (~20 min
  native children; needs Intel-brew qemu/mtools/cabextract/tesseract on
  PATH, 13 rows #5–#11) → same handoff. Tier-c failure does not block M3
  (pre-provisioned entry, §3.3a).
- **Kill signature:** `Could not start Python:` / script-not-found =
  R0-or-P3 not in effect (fixture/config failure — fix prep, don't debug
  `tl`); success followed by exit 11 `cannot re-exec` = exec intercept
  missing (13 row #14 signature); modal `runModal` hang = delegate nil-chain
  on the panel/alert path (name the selector).

### M3 — Unicorn engine boots a Win98 machine to the desktop

- **Entry:** M2 pass *or* §3.3a pre-provisioned machine (record which);
  machine folder ready (`HostSettings::Ready`).
- **Needs:** NZCV + timer MRS (06, 04 §3.4); guest setjmp/longjmp shadow
  (04 §3.3); `uc_neo98_*` dlsym guest-resolution verified non-stub
  (04 §3.6 pre-flight: log resolutions before any hang-hunt); errno sync
  (46); exec intercept already in (restarts during boot/first-logon);
  signals *recording* minimum (08-P14a: guest dispositions recorded, host
  fault disposition never surrendered); `NEO98_GPU=none` (16), SDL dummy
  driver, `NEO98_UNCAPPED=1` recommended (no vsync pacing under interp).
- **Acceptance:** boot log reaches a quiet point (no runnable guest thread
  300 ms, PERFORMANCE.md `idle=` method); `NEO98_HOST_SHOT` pixel dump shows
  the Win98 desktop (teal, icons, taskbar); steps/wall recorded. Gate is
  **completion ≤4 h watchdog**, not speed (04 §3.8 estimate: first logon
  ~10 s native CPU → 0.5 h–hours here).
- **Kill signature:** first `uc_emu_start` exit resumes inside `tl`
  dispatcher (setjmp shadow missing/wrong); wrong-results-only-after-helper
  pattern (NZCV); steps advancing forever with no host calls and
  `counted=true` budget (04 §3.6 stub poisoning — check the §3.6 log first).

### M4 — A Win98 program runs: Notepad, typed and saved

- **Entry:** M3 pass.
- **Needs:** M3 stack (fibers already proven, 09; Win16 hosted modules run
  on the Unicorn main engine — no dual wrapper in unicorn-only mode, 04 §2);
  drive-C write path fidelity (errno/stat family qualified by fixtures).
- **Acceptance:** scripted input (`NEO98_HOST_INPUT`, PERFORMANCE.md method):
  Notepad opens (shot), type 1000 chars, File→Save, **host-side byte-exact
  file appears in the drive-C folder**, Notepad closes, machine still alive
  at a quiet point. One full pass minimum; repeat only if wall permits
  (04 §3.8: Notepad launch 0.06–0.12 s native CPU → tens of seconds to
  minutes here). Native baselines for contrast: PERFORMANCE.md table.
- **Kill signature:** saved bytes wrong/truncated with no diagnostic
  (silent corruption outranks hang — stop and fixture errno/prot);
  first modal dialog never returns (main-queue `dispatch_after`/timer
  starvation — guest-class/GCD tier gap, name it).

### M5 — Usable Explorer (visible desktop, Start menu, clean quit/restart)

- **Entry:** M4 pass; visible-window config (`SDL_VIDEODRIVER=cocoa`).
- **Needs:** presentation via **host-SDL routing** (05 Stages 1–2: SDL
  window/event loop native; audio callback thunk via generalized
  `run_guest_fn3`, or dummy audio accepted) — guest-SDL Cocoa is fatal
  today (16 §4.2: SDL's own guest classes + host→guest `drawRect:`);
  menu-target guest messages (35/08 tier extended to `NEO98MenuTarget` —
  initial degradation acceptable: menu bar renders, actions inert,
  documented); signals delivery (08-P14b) for SIGINT/SIGHUP clean exit,
  or AppKit terminate path proven instead; exec intercept proven on
  Win98 Start→Restart (`execv` reopen, 13 row #15).
- **Acceptance:** `screencapture` shows the SDL window titled
  `Neo98 - Windows 98 on ARM64` with live desktop; Start menu opens;
  Explorer opens `C:\WINDOWS`; double-click `NOTEPAD.EXE` opens a second
  program; Explorer closes; Cmd-Q/close → exit 0 ≤5 s; relaunch boots to
  desktop (settings/machine persisted); Start→Restart survives via exec
  intercept (new `tl` pid, same machine).
- **Kill signature:** crash in host libobjc/AppKit dispatching to a guest
  IMP (any selector reached without trampoline — log class+selector);
  SDL window creation succeeds but never presents (guest-SDL path taken
  against this plan — switch to host-SDL, don't debug Cocoa guest classes).

---

## 5. Prioritized `tl` patch list

Ordered by milestone need. "Blocks" = blocks-startup (M0–M2 path),
blocks-M3 (engine), blocks-later (M4/M5 or deferred). Sizes relative
(S ≲150 lines/one spec chapter · M one subsystem · L multi-spec).
Every item references its spec — this plan re-specs nothing.

| # | Patch | Spec(s) — implement these, don't reinvent | Size | Blocks |
|---|---|---|---|---|
| P1 | **Initializer-spin triage** (diagnostic first: which of 114 inits, which loop, which lock/condition; a20 signature §2) | — (evidence: §2/a20, 01 §8) | ? until triaged | **M0 exit** |
| P2 | Guest `dlopen/dlclose/dlerror` + handle-aware `dlsym` | agents-next/21 | S — **landed in tree; verify** (a20 SDL3 load) | M0 (verify) |
| P3 | `_NSGetExecutablePath`/`_dyld_*` fakes fire; both Darwin path forms stored separately | agents-next/41 §2, 22 §3.1 (17-P0) | S | **M2** (bundle identity; M1 window pixels don't need it) |
| P4 | `MRS/MSR NZCV` pack/unpack + `CNTVCT_EL0/CNTFRQ_EL0` real values; defined-0 other MRS | agents-next/06 (NZCV clause), agents-neo98/04 §3.4 | S | **M3** (first helper-crossing flag use) |
| P5 | Guest `setjmp/_setjmp/sigsetjmp/longjmp/siglongjmp` shadow (snapshot `Cpu`+SP+LR keyed by guest `jmp_buf`) | agents-neo98/04 §3.3 (no agents-next spec exists) | S/M | **M3** (first `uc_emu_start` exit) |
| P6 | Guest-memory ObjC runtime MVP: walk guest `class_ro_t` by SEL text, interpret guest IMPs, bridge only at host-class crossings; `objc_msgSendSuper2` included | agents-next/35 (route A) + agents-app/07,09,10,11; shapes per agents-neo98/16 §4.0 | L | **M1** |
| P7 | Host-IMP trampolines + mirror classes (delegate/target-action/observers), context snapshot/swap, exception containment | agents-app/08,09 | L | **M1** (NSApp/NSWindow delegates) |
| P8 | Blocks: L1 guest copy/release emulation + L2 nestable `tl_guest_call`; L3 host-mirror profiles per catalogued API (NSTask `terminationHandler` first) | agents-next/36 + agents-app/22 | M (L1+L2) / M (L3 profiles) | **M1** (L1/L2), M2 (L3-NSTask) |
| P9 | GCD: `dispatch_async/sync/after/once` block proxies to host libdispatch; main queue mode B (host singleton pumped by `[NSApp run]`) | agents-next/37 + agents-app/23,19 | M | **M1** |
| P10 | `[NSApp run]`/`sharedApplication` topology: activation policy, interpreter freeze inside host runloop, guest exit on terminate | agents-app/15,16,19 (MiniApp `[app run]` precedent) | M | **M1** |
| P11 | Exec/spawn whitelist: intercept `execv/e, execvp/e, posix_spawn(p)`; self-target → re-exec `tl-run <guest> <orig argv[1..]>`; arm64-other → clean `ENOEXEC`; native → forward. `fork` stays generic (13-R1 child never returns to guest code) | agents-next/41 §5–8 + agents-neo98/13-R1 | S (~80–120 lines, 13) | **M2 exit, M5 restart** |
| P12 | `opendir→opendir$INODE64` remap + `$UNIX2003/$NOCANCEL` suffix-strip retry on stat family | agents-next/50-N1.3 (via agents-node/18 §3.3/§7) | S | M3 (drive scans at boot) |
| P13 | Guest errno cell: **min** = capture host errno at host-call return into TCB+8 cell, `___error` returns guest cell; full = per-call-class sync policy (preserve guest cell across synthetic intercepts) | agents-next/46 + 06 (TCB layout) | S (min) / M (full) | **Startup IO paths (M0–M3)** — land min at M0, full by M3 |
| P14 | Signals: (a) registry recording + `SIG_IGN` half-forward, guest masks never host-installed, `SIGSEGV/BUS/ILL` host dispositions stay `tl`'s; (b) delivery at safe points via guest-call | agents-next/08 (MVP §4; (a) subset early) | M | (a) M3 hygiene, (b) **M5** quit |
| P15 | Host-SDL routing: (1) exclude SDL from guest load + host-first `SDL_*` resolution (Intel-brew compat+SDL3 preloaded in `tl`); (2) audio-callback thunk (`run_guest_fn3` generalization, qsort precedent) | agents-neo98/05 §§6–7 (no agents-next spec) | S + M | (1) M0-gate/M5, (2) M5 audio |
| P16 | `pthread_key_*` virtualization (512-slot tl table, dtor drain ≤4 passes) + `pthread_exit` unwind-to-sentinel | agents-next/07 | M | later (SDL/libc++ thread exits; DOS std::thread) |
| P17 | `std::thread` guest-lambda trampoline (intercept libc++ thread-create entry, run guest start-routine interpreted) | agents-neo98/09 (no spec) | M | later (DOS VM thread, DNS threads) |
| P18 | `mmap` registry v2 (`guest_prot` authority, interpreter enforcement, APRR family whole, `madvise` guard) | agents-next/02,43 (audit: agents-neo98/08) | M/L | later — **not** needed for Unicorn MVP (04 §3.1); prerequisite only for FEX revival/fault fidelity |
| P19 | `hv_*` clean-fail intercept (return real `HV_*` errors, never stub-0 success) | agents-neo98/01 §9.5 (no spec) | S | later (guardrail; ARM64 apps are non-goal §6) |
| P20 | `__cxa_throw` loud intercept now; full guest EH unwinder deferred | agents-next/38 + agents-app/41 | S (loud) / L (full) | later (Neo98 runtime ~throw-free: one `bad_alloc` catch in `sound_mixer.cpp`) |
| P21 | sysctl MIB-form completion; `armv8_*` feature dials stay 0 until decoder lands | agents-next/50-N1.2 | S | later (TCG probing fails safe, 04 §3.5) |

Explicitly **not** on the critical path (don't let them in early):
FEX signal protocol + `mach_vm_remap` fidelity (03/04 §4 — research, only if
Unicorn speed proves insufficient *and* P18 lands); saved-state FEX restore
(04 §1.2 leak — states deferred, §6); seamless-mode guest windows (16 §4.2);
DOSBox core under `tl` (dlopen works via P2, but DOS is §6 non-goal);
`tl`'s own JIT/block-cache (agents-next/33 decision thresholds apply at M3's
measured wall — see honesty clause).

---

## 6. Non-goals & honesty clause

**What "running" will NOT mean at any milestone in this plan:**

1. **Not fast, by a measured-or-unmeasured factor of ~200–2000×.**
   `tl` interprets Neo98's C++ *and* libunicorn's translator *and* unicorn's
   generated ARM64 (04 §3.8: ~0.3–2M x86 guest insns/s end-to-end estimate,
   unmeasured until M3). Anchors: native Notepad launch 0.06–0.12 s CPU,
   first logon ~10 s CPU (docs/PERFORMANCE.md, Linux-native) → expect
   **tens of seconds to minutes per program launch, 0.5 h–hours to first
   desktop**. M3's gate is completion inside a 4 h watchdog with published
   steps/wall/MIPS — if the measured projection blows past it, the outcome
   is the honest-failure clause (§7), never a watchdog raise (agents-next/33
   thresholds govern the block-cache/JIT follow-up decision).
2. **Not self-installing by default.** Neo98 contains no Microsoft software
   (README): a Win98 SE CD image + product key (or a copied existing drive
   C:) are required before any Win98 program can run — there is no
   single-program back door (10 verdict). The 20-minute QEMU install runs
   as **native host children** (R0/pre-provisioned, 12/13); `tl` never
   interprets QEMU or CPython toolkit binaries for setup. In-guest install
   (M2 tier-c) proves the *assistant*, with host-side tools doing the work.
3. **Not FEX.** Default-backend FEX is excluded by evidence (03: three
   independent fatals). `NEO98_CPU=fex` under `tl` is unsupported; saved
   states written under FEX will not restore (04 §1.2) — game-machine
   save states are a non-goal for M0–M5.
4. **Not a desktop for daily use.** Explicit non-goals: seamless mode +
   Dock helpers (13 row #17: accept degradation, dock off), game machines
   (fork/exec paths exist via P11 but Finder-launched `<Game>.app` bundles
   never enter `tl`, 13 row #16), DOS programs/DOSBox-at-runtime, Media
   Center/Kodi (`NEO98_WITH_HOST_MEDIA=0` in releases anyway), camera /
   microphone / location / Wi-Fi names (CoreWLAN/CoreLocation/AVFoundation
   host-forwards may nil — cosmetic), Direct3D/OpenGL/Glide 3D
   (`NEO98_GPU=none`: software 2D GDI only, 16 §3), self-update (R0 removes
   `release.json` by construction, 13 row #1), and ARM64 Windows programs
   via Hypervisor (01 §9.5: host Intel HVF cannot run arm64 vCPUs; P19 makes
   it fail cleanly with Neo98's own dialog instead of hanging on stub-0).
5. **Not native identity.** The WindowServer/TCC/process identity seen by
   macOS is the `tl` binary, never the guest bundle (agents-app/49-R7
   doctrine; 05 §6 process shape). No Dock icon as "Neo98.app", no guest
   entitlements effect (14: signing is inert under `tl` — neither help nor
   hindrance), no LaunchServices document-open beyond argv/env handoff.
6. **Not pixel-perfect proof until M5.** M3/M4 evidence is headless
   (`SDL_VIDEODRIVER=dummy` + `NEO98_HOST_SHOT` dumps, upstream's own test
   mode, 16 §3) — proves the machine, not WindowServer presentation. Only
   M5's `screencapture` of the Cocoa window (via host-SDL, P15) proves a
   visible desktop on this Intel Mac.

---

## 7. Risks, kill criteria (summary) & definition of done

| # | Risk | Mitigation / kill criterion |
|---|---|---|
| R1 | M0 spin owner is FEXCore static init → DMG binary unusable even headless | Triage first (P1). **Kill→Route B** (§1.3.1) if spin is FEX-init and not `tl`-fixable at P5 size. |
| R2 | Guest-ObjC tier (P6+P7+P8+P9+P10) is the long pole (three L/M subsystems before first pixels) | Fixture-per-selector discipline (16 §4.0 shapes list); every unknown selector = named abort + coverage log. **Kill (K-OBJC):** if compiled Neo98/SDL code dereferences receiver `isa`/ivars directly at scale (agents-app/49-M4 kill criterion), stop and re-plan the tier — never raw-pointer passing. |
| R3 | Unicorn speed wall at M3 (04 §3.8 is an estimate, not a measurement) | Measure at M3 with bisected steps. **Kill (K-PERF):** first-desktop projection >4 h at measured MIPS → publish numbers; follow-up decision per agents-next/33 (block cache vs `tl`-embedded Unicorn backend vs Route D′ native port) — watchdog raises are not a pass. |
| R4 | Silent corruption (errno/prot/stub-0) worse than crashes | M0 greps stub list to benign-only; M4 saved-bytes check is the corruption gate. Any silent-wrong byte at M4 stops the ladder for a fidelity fixture (P13/P18 as indicated). |
| R5 | Live-tree drift (specs cite `src/tl.c`; tree is split + actively edited — dlopen landed mid-audit) | Re-verify every "landed/absent" claim at M0 entry (`grep` anchors in §2); `make test` green is entry+exit for every milestone (50-R1). |
| R6 | Assets/licensing: no Win98 ISO/key on this machine at writing (18 §0 bounded search; 10) | M3 entry blocked until user supplies ISO+key or existing C: copy. Plan never downloads Microsoft media. |

**Definition of done:** M5's acceptance (§4) met on the pinned fixture —
visible desktop, Start→Explorer→Notepad, clean quit, restart-via-exec —
with `make test` green throughout and steps/wall/MIPS published per gate.
The honest-failure outcome at M3 (measured wall past the 4 h watchdog with
33-threshold analysis attached) is a successful execution of this plan, not
a failed gate: it prices the `tl` speed follow-up (block cache / embedded
backend / Route D′) from measurements instead of guesses. Everything beyond
M5 (FEX revival, seamless, DOS, 3D, save states, ARM64 guest apps) is
separately scoped work, priced by the patch table above — not smuggled into
M0–M5.
