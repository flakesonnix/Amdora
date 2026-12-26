# 12 — Neo98 QEMU dependencies (build-time & runtime, macOS) under tl

| | |
|---|---|
| Agent | 12 — qemu deps |
| Host | Intel x86_64 macOS (`uname -m` = x86_64; no `/usr/local/bin/qemu*`, no `/opt/homebrew/bin/qemu*`, `which qemu-system-i386` empty — verified this run) |
| Neo98 source | `/private/tmp/neo98/` (same tree shipped in `~/Downloads/Neo98.dmg`; DMG also mounted at `/Volumes/Neo98`) |
| tl source | `TranslationLayer/src/hostcall.c`, `interp.c`, `host_call.s` |
| Scratch | `/tmp/neo98-a12/` (greps, probes: `probe{,2,3}.c`) |

## Verdict in one paragraph

Neo98 uses QEMU in exactly **one production role**: a headless
`qemu-system-i386` (TCG, `-M pc -cpu pentium2`) that boots the user's
Win98 SE ISO **once**, during first-run setup, to install Windows onto a raw
disk that is then copied to drive C:. There is **no** `qemu-system-x86_64`,
**no** `qemu-x86_64`/`qemu-*-user`, **no** `qemu-img` anywhere in the tree
(rg: 0 hits). Everything else is (i) build/release-time toolkit building and
smoke tests, (ii) opt-in/mock tests, (iii) historical "measured under QEMU"
oracle prose in docs/comments, or (iv) Unicorn — a QEMU-derived *library*
linked in-process, not a QEMU binary exec. Normal running of an
already-installed Neo98 never execs QEMU.

Under tl today there is **no exec/fork/spawn intercept at all**: guest
`fork`/`execve`/`posix_spawn`/`system`/`popen` ride the generic host-call
forward to host libSystem. I probed this live (arm64 C probe under
`tl-run`, §3): fork+execve and posix_spawn of a **host x86_64** target
work and the child becomes that binary; the same calls with an **arm64**
target fail cleanly with EBADARCH(86); a **direct main-process**
execve(host) succeeds and *replaces tl entirely*. So the bundled arm64
QEMU (and arm64 bundled Python reached via NSTask) fail cleanly but
uselessly, while a host-arch QEMU reached through `subprocess.Popen`
(fork-child) would actually work. Recommendation (§4): **forbid/rewrite
at the tl exec intercept + pre-install drive C: host-side; do not bundle
arm64 QEMU as a guest for v1; a stub is only acceptable as fail-fast.**

---

## 1. Every QEMU use site, with verdict

Categories from the brief: **(a)** import Win98 assets, **(b)** run setup
helpers, **(c)** boot something, **(d)** build-time comparator/oracle only.

### 1.1 Production runtime — first-run setup (the only real boot)

| # | Site | What execs what | Cat. | Verdict under tl |
|---|---|---|---|---|
| R1 | `tools/setup_win98.py:323-336` `qemu_args()` | builds argv `["qemu-system-i386", "-L" <toolkit>/share/qemu?, "-M","pc","-accel","tcg","-cpu","pentium2","-m","128","-smp","1","-vga","cirrus","-nic","none","-display","none","-no-reboot","-serial","file:…","-monitor","unix:…", "-drive",disk raw ide0, "-drive",iso cdrom ide2 readonly]` (+ floppy `once=a,order=c` on first boot) | (c)+(b) | Bare name → PATH-resolved (§2). Boots DOS floppy→CD→Win98 Setup headless, serial milestones `NEO98_*` (`:49-55`), monitor screendump/sendkey (`:353-368,519-527`). This is a genuine system boot, repeatedly (below). |
| R2 | `tools/setup_win98.py:562-661` `_run_setup()`, Popen at `:584-585` | `subprocess.Popen(qemu_args(...), stdout=qemu.log, stderr=STDOUT)` in a loop of **up to 8 boots** (`:572`); fresh process per guest reboot because `-no-reboot` exits (`:577-579,657`); terminate/kill on completion/cancel (`:620-650`) | (c) | Exec is in a **fork-child** (Popen default `close_fds=True` → fork+execve path in CPython `_posixsubprocess`; posix_spawn route also generic, §3). Host-arch qemu → works, parent tl guest waits via host `waitpid`. Bundled arm64 qemu → child execve EBADARCH, parent gets OSError/exit-127, `_run_setup` raises "QEMU stopped before Setup completed" (`:656`), `main()` catches OSError → exit 1 (`:1128,1157`). Fail-clean at app level, install impossible. |
| R3 | `tools/setup_win98.py:4-17,940-1002` `setup()`/`finish()` | After R2: `validate_disk()` (mtools `mdir`, `:664-671`), writes `state.json`, `finish()`→`import_folder(disk,…)` copies the installed disk into the Win98 folder (drive C:), registry/checksums (`:940-946,996-1000`) | (a) indirect | QEMU is the *producer* of the asset (the installed disk); the import/copy itself execs **no QEMU** (mtools/cabextract/python only). "After that nothing reads the disk image again" (`:13`). If R2 fails, (a) never happens. |
| R4 | `tools/host_setup.mm:27-67,464-482,593-698` (macOS assistant) | `Tools[]={"qemu-system-i386",…}` (`:27`); `Toolkit()` = bundled `Contents/Resources/toolkit` if `access(bin/qemu-system-i386,X_OK)` else checkout `build/setup-toolkit` (`:32-43`); `SetupPython()` = `<toolkit>/python/bin/python3` or `/usr/bin/python3` (`:44-48`); `ToolDirectories()` = toolkit/bin prepended to `NEO98_SETUP_TOOL_DIRS` or `/opt/homebrew/bin:/usr/local/bin` (`:49-67`); `install:` launches `NSTask` with `executableURL=SetupPython()`, argv `setup_win98.py --user --iso … --target … --work … --key-stdin --preview …` (`:635-640,653-672,691`) | (b) spawner of R1/R2 | **Double spawn, tl-hostile at layer 1.** NSTask is host Foundation code running natively in the tl process — tl dispatch never sees it. It execs the *bundled arm64* `python3.12` (shipped toolkit python pin is `python-macos-arm64`, `tools/setup_toolkit.py:120`, `tools/setup_toolkit.json` python-macos-arm64 entry) → kernel EBADARCH → `launchAndReturnError` fails → "Could not start Python" (`:696`). `access(X_OK)` (`:36,40`) checks permission bits only, **not arch**, so the arm64 toolkit is selected on Intel and masks the `/usr/bin/python3` + `/usr/local/bin` fallback. Only if the toolkit were absent would host-native python + brew qemu run (outside tl interp, would work). |
| R5 | `tools/setup_win98.py:58-63,1005-1025,1104-1110`; `neo98.py:530-531` | CLI `python3 neo98.py setup --iso …` → `setup_win98.setup()`; `--user` resets `PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:…` (`:1105`, dirs at `:1007`), `use_toolkit()` prepends `$NEO98_TOOLKIT/bin` (`:1010-1023`); `require_commands()`/`TOOLS` check via `shutil.which` (`:58-63,1024-1025`) | (b) | Same R2 exec reached from guest Python under tl: PATH order decides arm64-bundled (fail EBADARCH) vs host-brew (works in fork-child). `BREW_LINE="brew install qemu mtools cabextract tesseract"` (`:1025`) is the Intel fallback path `/usr/local/bin/qemu-system-i386`. |
| R6 | already-installed short-circuits: `setup_win98.py:908-928,952-954`; `host_setup.mm:85-95,610-616` | `win98_c.ready(folder)` → return 0, no tools checked; `InstalledDiskWaiting()` (state.json present) skips `checkTools`+key | — | **Normal app run with an installed drive C: never execs QEMU.** Setup is one-shot ("Running Windows 98 Setup once", `THIRD_PARTY.md:49`). This is the tl-viable mode (§4). |

No other production exec site mentions QEMU: rg `qemu-system` over
`src/` + host runtime (`tools/host_*.mm/.cpp/.h`) = 0 exec hits (comments
only, §1.4). The main app's other spawns (dock helper `posix_spawn`
`host_dock.mm:283-305`, game-machine/self restart `execve`
`host_game_machine.h:563,804,829`, update `posix_spawn`/`execv`
`host_update.h:265-285,357`) never target QEMU — but they corroborate
that Neo98 host code assumes native exec semantics (§3.3).

### 1.2 Build / release-time (host build machine; qemu built, not Homebrew's)

| # | Site | What | Cat. | Verdict |
|---|---|---|---|---|
| B1 | `tools/setup_toolkit.py:123-139,226-235`; pin `tools/setup_toolkit.json:2-7` (qemu 11.1.3, sha256-pinned) | Downloads QEMU source, `configure --target-list=i386-softmmu --without-default-features --enable-tcg --enable-pixman --disable-user --disable-tools`, `ninja qemu-system-i386` (`:138`) → `build/toolkit-work/qemu-…/build-neo98/qemu-system-i386` (`:125-126`), copied to `staging/bin/qemu-system-i386` + firmware `share/qemu/{bios-256k,vgabios-cirrus,vgabios-stdvga,kvmvapic,linuxboot_dma}.bin` (`:49,231-235`). **Binary arch = build-machine arch** (arm64 in shipped DMG: `file …/toolkit/bin/qemu-system-i386` → `Mach-O 64-bit executable arm64`, verified) | (d) build | Not a comparator — it *manufactures* the bundled R1 binary. On an Intel build machine it would produce x86_64 qemu. Running this builder under tl is out of scope (it execs configure/ninja/cc everywhere). |
| B2 | `tools/setup_toolkit.py:311-327` `check()` | `subprocess.run([<toolkit>/bin/qemu-system-i386, -L, <toolkit>/share/qemu, --version], env=clean_env)` — absolute path, version-only, no boot | (d) | Called from `build()` (`:275`) and `make_release_assets.py:177`. Under tl: arm64 target in fork-child → EBADARCH → `RuntimeError "does not run from the toolkit"` (`:326`). Clean fail. |
| B3 | `tools/check_release_bundle.py:37-61` `smoke_qemu()` | `Popen([<toolkit>/bin/qemu-system-i386,-L,…/share/qemu,-M,pc,-accel,tcg,-display,none,-nodefaults])`, wait 3 s, require still-running or rc 0/-15, reject `jit buffer` in log (`:59`) — TCG smoke, **no guest, no disk** | (d) | Callers: `make_release_assets.py:184` (Linux), `:204` (macOS release). Signing prerequisite: `sign_qemu()` allow-jit entitlement (`tools/mac_app.py:410-421,513-514`; `tools/qemu.entitlements`; `setup_toolkit.py:220-221`). Under tl an arm64 qemu cannot even `--version` (B2), so smoke fail-clean; a host-arch rewrite (§4) would make TCG smoke meaningful. |
| B4 | `README.md:136` `brew install llvm lld cmake ninja pkg-config sdl2 qemu mtools cabextract tesseract`; `README.md:151` apt `qemu-system-x86 …`; `docs/BUILDING.md:36,162,234-239` | Doc-only dependency lists. Note `docs/BUILDING.md:12` (macOS *app* build) omits qemu — app build needs it only via the toolkit copy step (`tools/mac_app.py:485-491`: copy `build/setup-toolkit` if present, else warn) | (d) | On Intel macOS `brew install qemu` → `/usr/local/bin/qemu-system-i386` (x86_64). This host has neither brew qemu — the R5 fallback is currently absent here. |

### 1.3 Test-only

| # | Site | What | Cat. | Verdict |
|---|---|---|---|---|
| T1 | `tools/test_win98_boot.py:92-139` | opt-in (`NEO98_BOOT_TEST_ISO`, `skipUnless` `:92`): `args=setup.qemu_args(…)` (`:106`), `Popen(args, SDL_VIDEODRIVER=dummy)` 2-boot media smoke | (c) test | Real boot, but env-gated; not in default suites. Same fork-child analysis as R2. |
| T2 | `tools/test_setup_preview.py:180-210` | `qemu=shutil.which('qemu-system-i386')`; if present `Popen([qemu,-display,none,-m,16,-nic,none,-monitor,unix:…])` screendump-capture smoke, else `SKIP` print (`:210`) | (d) capture | No disk/boot. Rest of file mocks `qemu_args` (`:122`). |
| T3 | `tools/test_setup_bootstrap.py:39`, `test_setup_iso_acceptance.py:91-94`, `test_setup_preview.py:88-122`, `test_setup_failures.py`, `test_setup_monitor.py:25,37` | `patch.object(setup,'qemu_args'/'run_setup')`, fake `(qemu)` monitor, `qemu.log` fixtures | (d) mock | No exec. |
| T4 | `tools/test_release_bundle.py:55-94,131-132` | `sign_qemu`/`smoke_qemu` with mocked Popen/codesign | (d) mock | No real exec. |
| T5 | `neo98.py:549` | comment: "The host suite … never boots QEMU" | (d) | Explicit design statement. |

### 1.4 Oracle prose & QEMU-derived library (no binary exec)

- **"Measured in Windows 98 SE under QEMU"** — ~70 files: most of `docs/*.md`
  (e.g. `docs/BUILDING.md` excepted; `DISPLAY-MODE.md:22,59,69,82,126`,
  `CONTROL-PANEL.md`, `DIRECTSHOW.md:27,89,116,125`, `ACCESSIBILITY.md`,
  `FIRST-START.md:29-30,85,112`, `FREEDOS-BOOT.md:54`…), comments in
  `src/*.cpp/.h/.inc` (e.g. `x86_hooks.cpp:814`, `win98_dib_raster.h:61`),
  fixture headers (`tools/start_errors_fixture.c:29`, `shell_fixture.py:5`).
  These record that Win32/DOS *fixtures* were run inside a real Win98 guest
  under QEMU during development to obtain expected values. **Category (d),
  zero runtime cost under tl** — the fixture binaries are Win98 guests of
  Neo98 itself, never re-executed by the tl host.
- **Unicorn (QEMU TCG lineage, in-process library):** `THIRD_PARTY.md:16`,
  `ARCHITECTURE.md:20` ("Unicorn, which is based on QEMU, runs 16-bit code…"),
  `tools/build_unicorn_host.py` patches `qemu/…` sources inside the Unicorn
  tree (`:54,197-258,734-755`…), `LICENSES/Unicorn-qemu-LICENSE.txt`,
  shipped `Contents/Frameworks/libunicorn.2.dylib`. Under tl this is just
  a guest dylib dependency of the arm64 Neo98 binary (tl already has a
  guest-load path for dlopen, `hostcall.c:795-825`) — **not** a qemu exec.
- **CMake:** `CMakeLists.txt` (Linux-only, `:3-5`) contains **no qemu**;
  only `NEO98_NO_UNICORN` (`:10`). macOS build goes through `neo98.py`/
  `tools/mac_app.py`, above.

## 2. Which paths/names are exec'd — complete inventory

Binary name is always **`qemu-system-i386`** (bare or toolkit-absolute).
Never `qemu-system-x86_64`, never user-mode, never `qemu-img`.

| Form | Where | Resolution |
|---|---|---|
| `"qemu-system-i386"` (bare argv[0]) | R1 `setup_win98.py:325`; T1 via `qemu_args` | PATH search at exec time. PATH order: **app:** `$NEO98_TOOLKIT/bin` > `$NEO98_SETUP_TOOL_DIRS` or `/opt/homebrew/bin:/usr/local/bin` > `/usr/bin:/bin:/usr/sbin:/sbin` (`host_setup.mm:49-54,662-666`). **CLI --user:** toolkit/bin > `/opt/homebrew/bin` > `/usr/local/bin` > system (`setup_win98.py:1007,1016-1022,1105`). **CLI plain:** toolkit/bin (iff `NEO98_TOOLKIT` set) > inherited PATH. Firmware `-L <toolkit>/share/qemu` only if that dir exists (`:324-325`). |
| `<toolkit>/bin/qemu-system-i386` (absolute) | B2 `setup_toolkit.py:317`; B3 `check_release_bundle.py:40`; T4 mock | `<toolkit>` = `build/setup-toolkit` (build), `$NEO98_TOOLKIT`, `<app>/Contents/Resources/toolkit`, or checkout `build/setup-toolkit` (`host_setup.mm:36-41`). |
| `shutil.which('qemu-system-i386')` → absolute | T2 `test_setup_preview.py:180,184` | Caller's PATH. |
| `…/build-neo98/qemu-system-i386` (build output) | B1 `setup_toolkit.py:126,138,231-232` | `ninja` target path, then copied — exec'd only later as toolkit/bin. |
| Existence-only (no exec) | `host_setup.mm:27,36,40,68-82`; `setup_win98.py:60,1024,1108` | `access(X_OK)` / `shutil.which` over the same dirs — **arch-blind**, which is why arm64 toolkit wins on Intel (R4). |

Shipped payload check (this host): bundled qemu **arm64**, bundled python
**arm64**, main `Neo98` **arm64** — all one arch family, none runnable by
the Intel kernel directly.

## 3. tl behavior today: execve / posix_spawn / system / popen / fork

### 3.1 Code reading (`TranslationLayer/src/hostcall.c`)

- `resolve_symbol()` (`:68-117`) resolves guest imports by `dlsym` on host
  `/usr/lib/libSystem.B.dylib` (x86_64) / `RTLD_DEFAULT` / guest libs
  (`:84-107`); unresolved → `host_stub` returning 0 (`:109-112`). Exec-family
  symbols **do resolve to real host functions** — they are not stubbed.
- `host_call_dispatch()` (`:557-885`) has explicit cases for dyld queries,
  `sysctlbyname`, TLS/`__call_once`, `qsort`/`bsearch`, `mmap`/`mprotect`/
  `munmap`, thread create/join, `atexit`, `exit`, `objc_msgSend`, guest
  `dlopen`/`dlsym`, FP math — **no case for `fork`, `vfork`, `execve`,
  `execv`, `execl*`, `posix_spawn{,p}`, `system`, `popen`, `waitpid`**.
  Everything falls to the generic tail (`:865-884`): registers x0–x5 (or
  variadic gathering for the three names in `variadic_fixed`,
  `:7-17,868-874` — `execl/execle/execlp` with fixed=1) + 8 stack slots →
  `tl_host_call` (`host_call.s:7-44`, SysV, `rax=0`).
- Guest pointers are host VAs into tl-registered regions (same process),
  so host `execve(path, argv, envp)`, `system(cmd)`, `popen` read guest
  strings/arrays correctly pre-exec. `posix_spawnattr_t` /
  `posix_spawn_file_actions_t` are 8-byte opaque pointers on both arches
  (verified: clang x86_64 `sizeof`=8, arm64 LLVM IR constant 8) — struct
  size is not a blocker on Darwin.
- `fork` is a plain host fork: `_Thread_local Cpu cpu` (`interp.c:4`) and
  the region/import registries are copied; both parent and child resume
  interpreting. Corroborated by `agents-next/41-execpath-spawn.md` §1.3
  (probe: posix_spawn arm64 → EBADARCH 86; fork+execv arm64 → exit 127)
  and `agents-next/08-signals-mvp.md` §6 ("A guest `execve` forwarded to
  host replaces `tl` entirely").

### 3.2 Live probes this run (arm64 probes under `tl-run` on this Intel host)

Clang `-target arm64-apple-macosx13.0`, run with
`TranslationLayer/tl-run` (scratch `/tmp/neo98-a12/probe{,2,3}.c`):

```
probe (fork+execve /bin/echo)      → "forkexec-host-ok", status exit=0
probe (posix_spawn /bin/echo)      → r=0, waited exit=0
probe2 (fork+execve <arm64>)       → child: "Bad CPU type in executable", exit=127
probe2 (posix_spawn <arm64>)       → r=86 (EBADARCH), pid=0
probe2 (system("/bin/echo …"))     → works, r=0
probe2 (popen("/bin/echo …"))      → works, contents read back
probe2 (direct execve <arm64>, main process) → returns -1, errno=86, tl still alive
probe3 (direct execve /bin/echo, main process) → REPLACED tl (printed, exit 0, no return)
```

### 3.3 Consequences per Neo98 exec pattern

1. **Popen(qemu) from guest Python (R2/T1) — fork-child exec.** Host-arch
   qemu in PATH first: **works today, unmodified** (probe 1). Bundled arm64
   qemu: clean EBADARCH→127→Python OSError→setup exit 1. No tl corruption.
2. **NSTask(executableURL=arm64 python) (R4) — host-side spawn, bypasses
   dispatch.** Host Foundation execs arm64 → EBADARCH → assistant error
   path, setup never starts. If toolkit absent, `/usr/bin/python3` runs
   host-natively and its Popen(qemu) is host-side too (brew qemu would
   work) — tl dispatch irrelevant at that layer.
3. **Direct main-process execve/execv/execl (none for QEMU in Neo98; but
   Neo98 self-restart/game-machine paths do this for *itself*,
   `host_game_machine.h:804,829`, `host_update.h:357`).** Target arm64 →
   returns -1/EBADARCH, caller `_exit`s (clean-ish). Target host-arch →
   **tl process is replaced mid-guest** (probe3) — silent loss of the
   entire guest. This is the one genuinely dangerous generic-forward
   case and must be intercepted regardless of QEMU (§4, P0-1).
4. **`system()`/`popen()`** — inherently fork+wait host-side; a shell
   command naming a host qemu works and returns (probe2). No Neo98 setup
   site uses them for qemu (setup uses Popen only, `setup_win98.py:73,140,
   263,268,383,584,668`).
5. Residual fork hazards (not qemu-specific): locks held across fork,
   guest-registered `pthread_atfork` handlers forwarded to host would
   execute arm64 bytes as x86_64 in the child (`agents-next/41` §1.3).
   CPython's `_posixsubprocess` child does minimal work before exec, so
   R2 is the benign case.

## 4. Recommendation

**Forbid the arm64-guest path, allow the host-arch fork-child path,
pre-install host-side. Do not bundle arm64 QEMU as a guest (v1). Stub
only as fail-fast.**

- **P0-1 (tl safety intercept, prerequisite for any exec):** in
  `host_call_dispatch`, add explicit cases for
  `execve/execv/execl*/execlep/execvpe` + record tl's main pid at interp
  start. If `getpid() == main_pid` (not a fork copy): **fail cleanly**
  (`errno=EBADARCH`/`ENOSYS`, return -1, log the target) — never forward,
  since success would destroy the guest (probe3) and no legitimate Neo98
  qemu site needs main-process exec. If in a fork child: forward
  (subject to P0-2). `fork` itself stays generic-forward (needed by
  Popen child) — note the atfork caveat §3.3.5 as known residual.
- **P0-2 (arch classification at exec/posix_spawn):** reuse the existing
  Mach-O arch probe (`dl_probe_arm64`, `hostcall.c:475-493`) on the target
  in `execve`-family + `posix_spawn{,p}` intercepts. If target is arm64
  and basename is `qemu-system-i386` (extend: toolkit `python3*`):
  (a) try host substitute — same basename under `/usr/local/bin`,
  `/opt/homebrew/bin` if it probes **not** arm64 — rewrite path, forward;
  (b) else return -1/EBADARCH with a diagnostic naming the host-side
  setup requirement. This converts today's accidental kernel refusal
  into an explicit, logged, clean failure, and makes R2/B2/B3 work
  whenever Intel Homebrew qemu is installed — with **zero** guest-side
  emulation of qemu. PATH-level shim alone is insufficient (R4 NSTask
  uses an absolute executableURL).
- **P0-3 (operational, zero tl code):** on Intel, create drive C:
  **host-side before running Neo98 under tl** — `brew install qemu …`
  (→`/usr/local/bin/qemu-system-i386`) then native
  `python3 tools/setup_win98.py …` / `neo98.py setup`, or a toolkit built
  on Intel (`setup_toolkit.py` produces x86_64 qemu+python there).
  tl then only runs the installed app (R6), which never execs qemu.
  First-run ISO setup *inside* tl is declared unsupported for v1.
  (Neo98-side hardening, optional: arch-check in
  `host_setup.mm:36,40` `Toolkit()` / `setup_win98.py:1010-1021`
  `use_toolkit()` so a wrong-arch toolkit is skipped in favour of
  `/usr/bin/python3` + brew dirs instead of failing at NSTask launch.)
- **Reject: bundle arm64 `qemu-system-i386` as a second tl guest.**
  Technically conceivable via fork-child → re-exec `tl-run <qemu>`
  (`agents-next/41` §6 design), but: qemu TCG JIT emits host arm64 code
  into mmap'd pages — tl strips `PROT_EXEC` for host (`hostcall.c:676`)
  and no-ops `mprotect` (`:696-699`), so JIT pages would be executed
  only as interpreted instructions (double emulation: Win98 x86 →
  arm64 JIT → x86_64 interpreter). A setup install that takes minutes
  natively becomes plausibly hours, through qemu's threads/signals/
  monitor-socket machinery on top. Enormous cost for a once-per-machine
  task that P0-3 solves natively. Revisit only if host-side setup
  becomes impossible.
- **Reject as functional, accept as diagnostic: stub qemu.** A stub
  `qemu-system-i386` exiting 0/1 makes `_run_setup` fail at `:656`
  ("QEMU stopped before Setup completed") — clean but pointless; the
  P0-2 EBADARCH+log is strictly clearer. Never stub it to *succeed*:
  `validate_disk` would then fail less clearly, and a fake-success stub
  risks `state.json` being written only after `validate_disk` — keep
  the failure at exec time.

### Bottom line per site family

| Family | Under tl on Intel, today | With P0-1/P0-2 |
|---|---|---|
| R1/R2 setup boot (bundled arm64 qemu) | fork-child EBADARCH → setup exit 1 | rewritten to host qemu if present (works), else explicit EBADARCH+log (clean fail) |
| R4 NSTask bundled python | host-side EBADARCH, assistant error | unchanged (tl can't see it) → use P0-3; optional Neo98 arch-check |
| R6 normal run, installed C: | no qemu exec | unchanged — the supported mode |
| B2/B3 toolkit check/smoke | EBADARCH clean fail | host-qemu rewrite makes both pass |
| T1/T2 real-qemu tests | T1 as R2; T2 SKIP/EBADARCH | as R2 |
| T3/T4 mocks, §1.4 oracle/Unicorn | unaffected | unaffected |
