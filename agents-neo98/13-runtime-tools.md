# 13 — Neo98 macOS runtime: external-tool exec audit (for running under tl on Intel x86_64)

Scope: the **bundled macOS app at run time** (`Neo98.app` = `tools/neo98_host.cpp` +
`tools/host_*.{h,mm}` + `Contents/Resources/setup/tools/*.py` + `Contents/Resources/toolkit/`).
Excluded: `neo98.py` build/dev commands (`app`/`build`/`test-*`, pip/clang/cmake — `neo98.py:57-191,552-567`),
all `tools/test_*.py` / `*_fixture*` / `build_*.py`, and guest `AUTORUN.INF` handling (in-process in the
guest engine; no host exec). Raw grep dump: `/tmp/neo98-a13/raw-exec-sites.txt`.

## How exec actually works under tl today (verified in `TranslationLayer/src/`)

- `src/hostcall.c:459` `host_call_dispatch()` has **no intercept for `fork`, `forkpty`, `execv/e`, `execvp/e`,
  `posix_spawn(p)`**. They fall through to generic forwarding (`hostcall.c:714-733`): the host x86_64
  libSystem function is called with guest arguments. Guest memory is host-mapped (`in_regions`), and guest
  `*_file_actions_*`/`argv`/`environ` arrays are built by forwarded host-libSystem code, so the structs are
  genuine host structs — forwarding is mechanically sound **iff the target binary is native x86_64**.
- `exec*` variadic forms are only special-cased for arg marshaling (`hostcall.c:11` `execl/execle/execlp` in
  `variadic_fixed`), then forwarded the same way.
- Guest self-`execv` therefore asks the kernel to run the **arm64** Neo98 binary on an Intel host → `ENOEXEC`.
  `posix_spawn` of the arm64 toolkit binaries likewise fails. Native targets (`/usr/bin/hdiutil`, `/bin/rm`,
  `/bin/cp`, `/usr/bin/python3`) work unchanged through the same paths.
- Two mechanisms bypass tl entirely and are safe if the target is native:
  - **NSTask** launched by host AppKit/Foundation code running inside the tl process
    (`host_setup.mm`, `host_menu.mm`) — child is a plain host process.
  - **subprocess from a native python** (once the setup python itself is a host process, all its children —
    mtools, qemu, tesseract, cabextract, 7zz — are ordinary host execs; tl is never involved).

## Call-site table (runtime-reachable)

"Fatal" = that user flow dies; "degradable" = code already continues without it.

| # | Phase | Call site | Binary + arguments | Reachable how / mechanism under tl today | Fatal? | Satisfier |
|---|---|---|---|---|---|---|
| 1 | Startup | `tools/host_update.h:253-287` `Spawn()` → `posix_spawn` (282); called `AtStart:384` (`install`, blocking `Wait`), `Watch::Look:541` (`check [--force] [--skip X]`), `Turn:606` (`clean`) | `<bundle>/Resources/toolkit/python/bin/python3 -I -B …/setup/tools/update_app.py <check\|install\|clean> --app <pkg> --release …/release.json --work … [--feed …]` | Guest `posix_spawn` → generic forward. Target is **arm64** toolkit python → spawn fails, `child=0` | Degradable: `AtStart` prints "failed" and continues (391-392); `Look` only notices if manual (542-543). Gated by `Supported()` (106-110): needs `release.json` + toolkit python `X_OK` + script readable | Omit `release.json`/toolkit in the Intel bundle ⇒ `Supported()==false`, updates fully off. No tl change needed |
| 2 | Startup | `tools/host_update.h:325-360` `Continue()` → `execv(program, argv)` (357) | self (new version path from `_NSGetExecutablePath`) | Only after a successful update install (#1) | Fatal for that start (`_exit(11)`) but unreachable if updates off | Covered by exec intercept below if updates ever enabled |
| 3 | Startup | `tools/neo98_host.cpp:4626,4642,4664,6960` → `tools/host_menu.mm:1005-1098` `Hdiutil()` NSTask: `info -plist` (1041), `attach -readonly -nobrowse -noverify -noautofsck -plist <image>` (1069), `detach -force <mount>` (1096) | `/usr/bin/hdiutil` (absolute) | **Menu → Insert CD-ROM** for non-dir, non-`.cue` images (incl. `.iso`) in `neo98_host.cpp:4611-4632`; detach on replace/eject/quit (`DetachAttached:669-676`). NSTask = host process, `/usr/bin/hdiutil` is native x86_64 ⇒ **works under tl today** | Degradable: attach fail → Notice, CD unchanged (4627-4630); detach fail → log only. Startup/settings CD needs no hdiutil: `--cdrom` `.iso`/`.cue`/folder is opened in-process by `HostCdImage::Image::Open` (`SwapMedium`, `neo98_host.cpp:591-605`) | None. Keep. Workaround if ever blocked: start with `--cdrom file.iso` or insert a folder/cue |
| 4 | Startup (no machine) | `tools/host_setup.mm:658-691` `launch:` NSTask (659 `executableURL`, 691 `launchAndReturnError`), env `PATH=<ToolDirectories>:/usr/bin:/bin:…`, `NEO98_TOOLKIT=<Toolkit()>` (665-671) | `SetupPython()` (44-48) = `<bundle>/Resources/toolkit/python/bin/python3` if toolkit present else `/usr/bin/python3`, args `-B …/setup/tools/setup_win98.py --user --iso <iso> --target <folder>/C --work <…/setup> --key-stdin --preview <png>` (635-639); import variant `-B win98_import.py <src> --target <folder>/C` (589) | App startup with no ready machine → setup assistant → Install / Use-existing. NSTask is host-side, but bundled toolkit python is **arm64** → launch fails on Intel: "Could not start Python:" (696), assistant stays up, install impossible. Note `Toolkit()` (32-43) only checks `access(X_OK)` on arm64 qemu, so its mere presence also suppresses the `/usr/bin/python3` fallback and the brew PATH fallback ordering | **Fatal for ISO setup and for existing-folder import** (both go through this NSTask) | Packaging: ship Intel bundle **without** `Resources/toolkit` (or with an x86_64 toolkit, see §Rec). Then `SetupPython=/usr/bin/python3` (native/universal), PATH falls back to `/opt/homebrew/bin:/usr/local/bin` (Intel brew) — all children native. Or pre-provision drive C (below) so assistant never runs |
| 5 | Setup-assistant (after #4 python is native) | `tools/setup_win98.py:58-63` `require_commands()` + `setup_win98.py:1024` `TOOLS`; also `host_setup.mm:27,464-482,610-616` `MissingTools()/checkTools` pre-gate | `qemu-system-i386 mformat mcopy mdel mmd mdir cabextract tesseract` via `shutil.which`/`access(X_OK)` in `ToolDirectories()` (toolkit/bin first, then `NEO98_SETUP_TOOL_DIRS` or `/opt/homebrew/bin:/usr/local/bin`) | Gate only — no exec. With arm64 toolkit present the gate passes spuriously (see #4) | Fatal (refuses install, message + brew line) if genuinely missing | Native x86_64 tools on PATH: Intel Homebrew (`brew install qemu mtools cabextract tesseract` — `/usr/local/bin` is already in both PATH constructions) or rebuilt x86_64 toolkit. `7zz` is **not** in TOOLS/tool kit — see #12 |
| 6 | Setup | `tools/setup_win98.py:73-76` `check_boot_files` (`mdir -a -i <floppy> ::<IO.SYS\|MSDOS.SYS\|COMMAND.COM\|HIMEM.SYS\|OAKCDROM.SYS\|MSCDEX.EXE\|FDISK.EXE\|EBD.CAB>` ×8); `263-265` `mdir ::JO.SYS` probe; `668-671` `validate_disk` (`mdir -a -i <disk>@@1048576 ::/Neo98.DONE`, `…/SYSTEM.DAT`, `…/USER.DAT`, `…/EXPLORER.EXE`, `…/KERNEL32.DLL`) | `mdir` (mtools) | subprocess of native python (#4) ⇒ native exec | Fatal: nonzero → `RuntimeError` (bad ISO / incomplete install) | Native mtools (brew/toolkit-x86_64). Pure-python FAT reader already exists (`win98_folder.copy_tree`) and could replace these `mdir` existence probes, but unnecessary once mtools is native |
| 7 | Setup | `tools/setup_win98.py:132-144` `run()` wrapper (`check_returncode`, fatal) used by: `fat_copy:151` `mcopy -o -i <img> <hostfile> <::dest>`; `prepare_disk:171` `mformat -i <disk>@@1048576 -F -v NEO98 ::`; `prepare_floppy:265` `mdel -i <floppy> ::JO.SYS`; `prepare_floppy:267` `mcopy -i <floppy> ::EBD.CAB <hostfile>`; `stage_finish:312` `mmd -i <disk>@@1048576 ::NEO98` | `mcopy`, `mformat`, `mdel`, `mmd` (mtools) | subprocess of native python | Fatal on failure (correct: disk/floppy staging) | Native mtools. Reimplementing a FAT12/32 writer in python is bounded (floppy + NEO98 dir, small files; reader exists in `win98_folder.py`) but pointless while qemu/tesseract still need native binaries |
| 8 | Setup (non-bootable ISO only) | `tools/win98_boot.py:36-45` `_run()` (60 s timeout, nonzero fatal, args never printed); `122` `mformat -C -f 1440 -B <bootsector> -i <floppy> ::`; `60` via `_copy()` `mcopy -o -i <volume> <tmpfile> <::dest>` (×~15: floppy files + disk `::IO.SYS`, `::/Neo98/*`, `::MSDOS.SYS`, `::CONFIG.SYS`, `::AUTOEXEC.BAT`, `::/Neo98/INSTALL.BAT`, `::/Neo98/MSBATCH.INF`) | `mformat`, `mcopy` (mtools) | subprocess of native python; reached from `setup_win98.py:988-991` when ISO has no El Torito image (`NoBootImage`, 959-962) | Fatal | Native mtools (same as #7) |
| 9 | Setup | `tools/setup_win98.py:268-269` `cabextract -p -F SYS.COM <EBD.CAB>` (`check=True`, stdout captured, `<1000` bytes fatal); `tools/win98_iso.py:323-327,350-353` `_extract()` `cabextract -q -p -F <name> <cabinet>` (bounded 30 s/size, `FileNotFoundError` → "cabextract is required") — used by `content_record()` ISO validation (`win98_iso.py:451-491`, unknown-ISO path) and `win98_boot.extract_boot_files()` (69-102: `WINBOOT.SYS…FDISK.EXE` from BASE5.CAB, `SYS.COM`/`RESTART.COM` from EBD.CAB) | `cabextract` | subprocess of native python. CAB **index** parsing is already pure python (`win98_iso._cabinet:230-287`); only folder decompression (MSZIP/LZX, spanning sets) is delegated | Fatal | Native cabextract (brew/toolkit-x86_64). A pure-python MSZIP-only extractor would cover many folders (zlib per folder) but LZX/spanning (EBD chain) needs libmspack — high effort/risk for zero benefit here |
| 10 | Setup | `tools/setup_win98.py:584-585` `subprocess.Popen(qemu_args(...))` up to 8 boots; args at `323-336`: `qemu-system-i386 [-L <toolkit>/share/qemu] -M pc -accel tcg -cpu pentium2 -m 128 -smp 1 -vga cirrus -nic none -display none -no-reboot -serial file:<serial> -monitor unix:<sock>,server=on,wait=off -drive file=<disk>,format=raw,if=ide,index=0 -drive file=<iso>,format=raw,media=cdrom,…,readonly=on [-drive file=<floppy>,…,if=floppy,index=0 -boot once=a,order=c \| -boot order=c]` | `qemu-system-i386` (toolkit or PATH) | subprocess of native python. QEMU binary must be x86_64 host binary — arm64 toolkit qemu cannot run on Intel at all (and must not be re-exec'd under tl: a TCG JIT interpreter under an interpreter is pointless) | **Fatal**: nonzero/early stop → `RuntimeError` (655-656, 660-661); serial milestones drive the whole install (49-55, 586-594) | Native x86_64 qemu-system-i386 (Intel brew or x86_64 toolkit rebuild; `-L` firmware path only when toolkit present, 324). **Irreplaceable** — Neo98's own engine deliberately does not boot Win98 Setup (real-mode DOS/FDISK/SYS); there is no in-repo substitute |
| 11 | Setup | `tools/setup_win98.py:383-395` `OCRProcesses.read()` `Popen(("tesseract", <screen.ppm>, "stdout", *opts))`, opts `()` then `("--psm","6")`, 5 s `communicate` timeout; async via `SetupPreview.text()` (477-492, ≥10 s apart); consumed by `handle_setup_dialog()` (537-559) + `screen_text()` (406-423) | `tesseract` (+ `TESSDATA_PREFIX=<toolkit>/share/tessdata` set by `use_toolkit():1016-1023` when toolkit present) | subprocess (thread) of native python; QEMU monitor `screendump` over unix socket (353-368) is in-process python | Degradable per call (`OSError`/`TimeoutExpired` → `""`, 420-421), **fatal in aggregate**: dialog titles/key-rejection are OCR-matched (177-193, 539-541); without OCR keys are never sent and setup stalls to timeout. Up-front gate (#5) turns "missing" into a clean refusal | Native x86_64 tesseract + eng model (brew). Alternative (not recommended first): template-match the 5 known EN/DE dialog titles on the screendump — brittle. Blind timed `sendkey` sequencing is a possible fallback but races guest timing |
| 12 | Setup (input unpack) | `tools/win98_source.py:126-130` `_sevenzip()` (`shutil.which(7zz\|7z\|7za)`); `181` `_pipe([prog,'l','-slt','-ba','-sccUTF-8','--',src])`; `245` `_pipe([prog,'x','-so','-y','-bd','-spd','--',src,name], out=iso)` (600 s) | `7zz`/`7z`/`7za` | subprocess of native python; **only for `.7z` input** (`installation_iso:208-251`). ZIP input is stdlib `zipfile` (224-240) — no exec. `.iso` input: no exec | Fatal for `.7z` only (`RuntimeError: 7z files require 7-Zip…`, 129); degradable by format choice | Pre-extract the ISO host-side, supply `.iso`/`.zip`, or put Intel-brew `p7zip` on PATH (`/usr/local/bin` already searched). Not bundled by upstream toolkit |
| 13 | Setup (existing-folder import) | `tools/win98_import.py:89-93` `copy_folder()` `/bin/cp -cRp <src> <staging>` (absolute path; APFS clone fast path); `win98_c.py:347-358` `cp -c -R`/`chmod -R u+w` | `/bin/cp`, `chmod` | subprocess of native python (#4). **Only** in non-`--user` dev setup: `snapshot_pristine` (called from `setup_win98.import_folder:824` only when `not user`) | Fatal (import fails cleanly) | None — `/bin/cp` is native universal. (`shutil.copytree` fallback already exists for non-macOS, `win98_import.py:87`) |
| 14 | Setup completion | `tools/neo98_host.cpp:1808-1817` after `RunAssistant` success → `execv(restart_program, again-without---machine)`; failure `return 11` | self (arm64 guest binary, `restart_program = HostSettings::Executable()` 1787, possibly launcher symlink 1790-1791) | Guest `execv` → generic forward → kernel rejects arm64 on Intel | Fatal for that launch (app exits 11 **after** successful setup; machine is ready, manual relaunch works) | tl exec intercept (#18) |
| 15 | Program launch / machine restart | `tools/neo98_host.cpp:6942` reboot path (`execv(program, host_arguments)`, 6926-6944; reason: ExitWindowsEx / menu Restart / update); `2499` state-load-failure restart (`_exit(23)` on fail) | self (`restart_program`/`real_argv[0]`) | Guest `execv` → generic → `ENOEXEC` on Intel | **Fatal**: machine restart (a normal Win98 Start→Restart) kills the app; user must relaunch manually and loses in-session menu changes kept in `host_arguments`/env (they survive a real execve, not a relaunch) | tl exec intercept (#18) — **mandatory for a usable runtime** |
| 16 | Program launch (game machines) | `tools/host_game_machine.h:556-570` `Run()` `posix_spawn(line[0], argv, environ)` + `waitpid`; used for `/bin/rm -rf <partial\|doomed>` at 680, 688, 760, 766. `777-812` `Spawn()`: `fork()` (788) → `setsid()` → `fork()` (794) → intermediate `_exit` → grandchild `open(/dev/null)`, `dup2`, `execve(line, env)` (804). `817-830` `Become()`: `execve(line, env)` in-process. Callers: `neo98_host.cpp:3546` (spawn game host), `3242` (spawn normal from game), `1243` (Become; fail → Alert + exit 11) | `line[0]` = launcher symlink→host exe or host exe itself (`StartLine:548-552`), args `--game-machine <folder>`; env from `SpawnEnvironment:833-859` (drops script/lock vars, adds log vars) | Guest `fork`/`posix_spawn`/`execve` → generic forward. `/bin/rm` is native ⇒ **works today**. Double-fork child then `execve`s arm64 host ⇒ `ENOEXEC` ⇒ `_exit(127)`, `Spawn` returns false. Parent `waitpid` is generic-forwarded host `waitpid` (works) | `/bin/rm`: degradable (return ignored in `Create`, best-effort cleanup). Game `Spawn`/`Become`: fatal for that launch only; normal in-process program launch (Start menu, double-click `.exe`, `--exe`) never execs — unaffected | tl exec intercept (#18) fixes the `execve` (target resolves via symlink to guest path). Fork itself must stay generic (see #18 risks). Note: double-clicking the generated `<Game>.app` in Finder runs `/bin/sh` script (`LauncherScript:462-466`) → symlink → arm64 binary — that exec happens **outside tl entirely** (LaunchServices), hostcall.c cannot fix it; launch game machines from inside the running host or via `tl-run <Neo98.app> … --game-machine <folder>` |
| 17 | Program launch (seamless Dock icons) | `tools/host_dock.mm:283-306` per guest program: writes `<Name>.app` bundle with copied `neo98-dock-helper`, then `posix_spawn(executable, ["--channel","3","--silent"?], actions{dup2 pair→fd3, CLOEXEC_DEFAULT, inherit 0-2}, environ)` (294); `bye\n` on socket to end (150-158) | arm64 `neo98-dock-helper` (copied from bundle `Contents/MacOS/`, `mac_app.py:474-479`) | Guest `posix_spawn` → generic → arm64 target fails; code handles it: `helper.pid` stays 0, pair closed, log line `helper=0` (308-312) | Degradable: guest program runs in main window, just no per-program Dock icon. Only in Dock/Silent modes (278); `Mode::Off` exists (206-210) | Accept the degradation (recommend `--seamless-no-dock` / dock off under tl), or optionally whitelist `neo98-dock-helper` in the tl posix_spawn intercept (#18) to run it nested under a second tl — cosmetic, not worth it first round |
| 18 | — (tl side) | `TranslationLayer/src/hostcall.c:459-733` `host_call_dispatch()` | — | No fork/exec/spawn intercept exists (see header). `NSGetExecutablePath`/`proc_pidpath`/`dyld_get_image_*` **are** already intercepted to report the guest path (460-491) — the hook a re-exec intercept needs | — | **Proposed whitelist intercept** (below) |

Out-of-scope/optional: Media Center Kodi `posix_spawnp("kodi",…)` (`tools/host_media/kodi.h:278`) exists only in
`NEO98_WITH_HOST_MEDIA=1` builds (not in releases, `THIRD_PARTY.md:35-37`); a host-installed Intel Kodi would work
via generic forwarding unchanged. `tools/update_app.py`'s own tools (`/usr/bin/codesign -dvv/--verify` 270/295,
`/usr/bin/hdiutil attach/detach` 307/316/415, `/usr/bin/ditto` 311/347, `/usr/bin/xattr` 324, and running the new
app `--version` at 403) are only reachable if #1's spawn works — with updates off they never run; if ever enabled
with a native python they are native system tools, except the `--version` probe of a new arm64 app correctly
fails on Intel (update rejected, degradable).

## Recommendation — cheapest satisfiable set

**R0. Packaging (zero tl code), do first.** Build the Intel bundle variant with:
- **No `Contents/Resources/toolkit`** (upstream toolkit is arm64-only: `setup_toolkit.py:120` hardcodes
  `python-macos-arm64`, everything built for the build host arch). Absence flips `SetupPython()` →
  `/usr/bin/python3` and `ToolDirectories()` → brew paths — both already coded fallbacks.
- **No `Contents/Resources/release.json`** ⇒ self-update machinery (#1/#2) inactive.
- Intel Homebrew provides `qemu mtools cabextract tesseract` (and optionally `p7zip`) at `/usr/local/bin`,
  which is in both PATH constructions (`host_setup.mm:52,666`, `setup_win98.py:1105`).
- **Pre-provision the machine folder**: run setup once natively on the Intel host
  (`/usr/bin/python3 tools/setup_win98.py --user --iso …` — pure stdlib python + native tools, no tl involved)
  or copy an existing machine folder. The resulting drive-C folder + journal is architecture-independent;
  under tl the assistant then never runs and **none of rows #4–#12 are on the runtime critical path**.

**R1. tl code (small, in `src/hostcall.c` `host_call_dispatch`, before generic forwarding).** Intercept
`execv`, `execve`, `posix_spawn`, `posix_spawnp` (and `execvp/execvpe` by path resolution):
1. Read path (`x0` for exec*, `x1` for spawn*) + argv/envp pointer arrays from guest memory (`rd_mem`);
   `realpath()` the target.
2. If it resolves to `g_guest_exec_path` (already maintained, `main.c:111`; covers the launcher symlink,
   `host_game_machine.h:90-96,548-552`): build host argv
   `[tl_self, "run", g_guest_exec_path, orig_argv[1..]]` (`tl_self` via host `_NSGetExecutablePath`,
   declared in hostcall.c; `tl-run` usage is `run <path> [args…]`, `main.c:185-208`), copy env strings
   (execve's envp, else host `environ` — guest `setenv` calls already mutated host `environ` via forwarding),
   `fflush`, and `execve(tl_self, …)` (spawn: host `posix_spawn` with same actions/attrs/envp).
   Fds without `CLOEXEC` survive exactly as under native execve — the guest's `KeepAcrossExec` lock
   (`host_single.h:80,133`) and `NEO98_HOST_ATTACHED` hdiutil mount (row #3) keep working.
   On failure return `-1`/`ENOEXEC` to the guest so existing error paths (`return 11`, `_exit(127)`) behave as designed.
3. Else if the target is an arm64 Mach-O (magic/cputype check): short-circuit `ENOEXEC` instead of calling the
   host function — makes rows #1/#17 fail cleanly and instantly on Intel rather than depending on kernel error codes.
4. Else (native `/usr/bin/*`, `/bin/*`): fall through to today's generic forwarding — already correct.
- Leave `fork` generic: `Spawn`'s child runs only `setsid/fork/open/dup2/execve/_exit` (all forwarded),
  then the intercept replaces it with a fresh tl — the parent/interpreter is untouched. Residual risk:
  host locks held by other (host-side SDL/AppKit) threads at fork instant; the window is tiny because tl's
  dispatch locks are held only briefly. **Needs one smoke test** (spawn a game machine, restart a machine).
  Do *not* re-exec the arm64 toolkit python/qemu under tl — interpreting CPython+extension .so's (guest
  `dlopen` → host `dlopen` of arm64 dylibs fails) and QEMU-TCG-inside-interpreter are dead ends; R0 avoids needing them.

**R2. Accept degradations.** Updates off (#1), Dock helper absent (#17, use `--seamless-no-dock`),
Finder-launched `<Game>.app` bundles don't enter tl (launch from inside the host or via
`tl-run <Neo98.app>`), `.7z` setup inputs need host `7zz` or pre-extraction (#12). Menu CD insert and
startup `--cdrom .iso/.cue/folder` work natively today (#3) — no change.

**R3. Only if self-contained ISO install on Intel is required:** rebuild the toolkit for x86_64
(`setup_toolkit.py` is arch-generic except the `python-macos-arm64` pin at line 120 — add an x86_64
python-build-standalone pin; qemu/mtools/cabextract build from pinned sources on Intel, tesseract from
Intel brew). Skip pure-python mtools/cabextract rewrites: they would still leave qemu + tesseract as
native binaries, so they buy nothing under tl.

### Bottom line

Under no-tl-change, a **pre-provisioned machine runs today** except machine **restart** (`execv`, row #15)
and post-setup/game-machine self-execs (#14/#16). The single tl change worth making is the R1 whitelist
exec/spawn intercept (~80-120 lines): it turns tl into a transparent re-exec target for the guest's own
binary while leaving native system tools (`hdiutil`, `rm`, `cp`, native python + qemu/mtools/cabextract/
tesseract/7zz via NSTask/subprocess) to run as ordinary host processes, which is both the cheapest and the
only sane way to satisfy the setup toolkit on Intel.
