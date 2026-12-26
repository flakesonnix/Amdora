# 17 — Neo98 startup filesystem paths vs `tl` host forwarding: bundle identity audit

| | |
|---|---|
| Agent | 17 — filesystem / bundle |
| Neo98 snapshot | `/tmp/neo98` @ `d8a5ab0e65d72147d1f48b9bd8da5254c0ae3d2b` (read-only) |
| `tl` snapshot | `TranslationLayer/src/{hostcall.c,main.c,interp.c,host_call.s}` as read during this audit (`hostcall.c` is being edited concurrently by sibling agents — line numbers below are as-read, ± drift possible) |
| Scratch | `/tmp/neo98-a17` |

## Verdict (ranked)

1. **P0 — bundle-identity leak (`_NSGetExecutablePath` fake is dead code).** Neo98 derives
   *everything* bundle-relative from `_NSGetExecutablePath` (`HostSettings::Executable()`),
   **not** from `CFBundleGetMainBundle` (Neo98's C++ core never calls it — grep §6).
   `tl` has a fake for it (`hostcall.c:558`) but it never fires: `resolve_symbol` strips
   exactly one leading `_` (`hostcall.c:70`), so the stored import name is
   `_NSGetExecutablePath` (Mach-O `__NSGetExecutablePath` → strip 1), while dispatch
   compares against `"NSGetExecutablePath"`. Same for the whole `_dyld_*` family
   (`hostcall.c:565,569,573,577`). Guest calls fall through to the generic host call
   (`hostcall.c:880-884`) and the **host** `_NSGetExecutablePath` answers
   `…/TranslationLayer/tl-run`. This is probe-verified prior art:
   `agents-next/41-execpath-spawn.md:51-73` (§1.2). `proc_pidpath` is the lone working
   fake (`hostcall.c:581`) because its C name has no leading `_`.
   Consequences are **not** a plain cold-boot failure of an installed machine (settings,
   logs, locks and drive C: are all `HOME`/CLI-derived, §1 — those work), but they kill
   (a) first-run setup (setup script/toolkit/python all resolved wrong → install cannot
   start), and (b) every restart/reboot (§3/F2). Since Windows 98 Setup restarts the
   machine several times (`README.md:58`), an end-to-end first install under `tl`
   cannot complete today. So: **#1 startup breaker for the setup path, P1 degradation
   for an already-installed machine** — refinement of the "bundle is #1" hypothesis.
2. **P0-companion — `execv(restart_program)` re-entry.** Even with F1 fixed, Neo98
   restarts itself by `execv(Executable())` (`neo98_host.cpp:1815,2499,6942`). `tl` has
   no exec intercept (grep: zero hits in `hostcall.c` dispatch): the host kernel either
   execs `tl-run` with guest-shaped argv (child `tl-run` parses guest argv[1] as *its*
   guest path → `load_file` fails 126, `main.c:195-208`) or tries to exec the arm64
   binary natively (`EBADARCH`). Fix F2 is required for setup/reboot to survive.
3. **P1 — `opendir` has no `$INODE64` remap.** `tl` remaps `stat/fstat/lstat/fstatat/
   statfs/fstatfs/getfsstat` (+`*64`) at resolve (`hostcall.c:86-91`) but not `opendir`
   (known gap: `agents-next/50-integration-plan.md:42,142`). Neo98 scans drive folders
   with `opendir/readdir` at boot (`host_volume.h:1072-1083,1229-1247`,
   `host_setup.mm:165-220`). The `readdir` translator (`hostcall.c:761-793`, kernel
   `d_name@8` → arm64 dirent64 `d_name@21`) rescues the `d_name`-only consumers Neo98
   actually has — this works today, but only via the translator, and adding the
   `opendir$INODE64` remap (F3) is the belt-and-braces fix.
4. **Everything else at startup just works** by generic forwarding: `HOME`-based
   settings/logs/`~/Neo98/C:` creation, `flock` single-instance + hand-off files,
   ISO/CUE via `open/pread`, anonymous `mmap` reservations, `statvfs`, `clonefile`,
   `copyfile`, `removexattr` — because guest buffers/strings are host-mapped VAs and
   these are plain GP-arg calls (§1, §4). No `CFBundle` impersonation is needed for
   Neo98 startup: its three `NSBundle.mainBundle` uses are all fail-safe guards (§2.3).

---

## 1. Startup path inventory (macOS) and `tl` verdict per path

Startup order in app mode (`tools/neo98_host.cpp:1684-1828`): bundled-DOS-core env
(`:1692-1693`) → update command/start (`:1708,1714`) → `Load(settings)` (`:1709`) →
game-machine resolution (`:1718-1750`) → single-instance lock pre-check (`:1767-1771`)
→ `RedirectLog()` (`:1773`) → `restart_program = Executable()` (`:1787`) → setup
assistant if machine not ready (`:1792-1817`) → make log dir, `chdir` off `/`
(`:1819-1823`) → argv rewrite (`:1824-1827`) → volume mount + second lock acquire
(`:1875-1896`) → registry/clock attach (`:1931-1939`) → … → reboot `execv` (`:6942`).

### 1.1 `HOME`-derived paths — `getenv("HOME")`, never `NSHomeDirectory`

Neo98's home is `getenv("HOME")` with `/` fallback (`tools/host_settings.h:105-109`).
Grep: **zero** `NSHomeDirectory`, `NSApplicationSupportDirectory`,
`NSSearchPathForDirectoriesInDomains(NSApplicationSupport…)`, `getpwuid` home uses in
`src/`+`tools/` C++ (one `NSDesktopDirectory` search, §1.7). Under `tl`, guest
`getenv` resolves to host `getenv` on the shared `environ` (guest `setenv` writes the
same host `environ` — e.g. `NEO98_LOG_DIR` at `neo98_host.cpp:1745-1747` stays
consistent). The guest-stack envp copy (`main.c:126-144`) is only the crt startup
snapshot; Neo98 never reads `envp` directly. **Verdict: works**, as long as `tl-run`
is launched with a sane `HOME` (terminal/`open` both give the user's).

| Path | Neo98 anchor | Created/read | `tl` verdict |
|---|---|---|---|
| `~/Library/Application Support/Neo98/settings.ini` (+ legacy `…/ARM98/` migration, `tools/legacy_data.h:13,38`) | `host_settings.h:111-124` (`Directory()`), `:144` (`File()`), override `NEO98_SETTINGS_DIR:113` | `fopen("r")` load (`:217-222`); save via `<file>.neu` + `rename` (`:304-356`, tmp `:308-309`, rename `:355`); dir made by `MakeDirectories` mkdir-p 0755 (`:165-175,306`) | Plain `open/mkdir/rename/fopen` on host paths → **works** |
| `~/Library/Logs/Neo98/` (+ legacy migration) | `host_settings.h:125-137` (`LogDirectory()`), override `NEO98_LOG_DIR:127` | see §1.3 | **Works** |
| `~/Neo98` machine folder (default), legacy `~/ARM98` migration if `C/.neo98-setup.json` present | `host_settings.h:145-152` (`DefaultMachine()`); `~/Windows 98` fallback when occupied (`host_setup.mm:177-185`) | existence probes only at startup | **Works** |
| `~/Neo98/C` = drive C: (or machine folder itself if it carries `.neo98-setup.json`) | `host_settings.h:179-191` (`DriveC`/`Ready`); built AppCommandLine `--drive-c`, `--system-tree` (`neo98_host.cpp:1291-1298`) | `Ready()` gates boot vs setup assistant (`neo98_host.cpp:1792`) | **Works** (§1.2) |
| Game-machine settings/logs | FileOverride = `<folder>/settings.ini` (`host_settings.h:138-144`, `neo98_host.cpp:1735-1736`); logs `<LogDir>/Spielmaschinen/<leaf>` (`neo98_host.cpp:1746`) | as above | **Works** |
| Setup work dir `<SettingsDir>/setup` | `host_setup.mm:84`, made `:622`; per-attempt `state.json` probed `:87-95` | mkdir-p + `NSFileManager contentsOfDirectoryAtPath` (`:90`) | Works (Foundation host call, §1.7) |
| Dock bundles `<SettingsDir>/Programme/` | `neo98_host.cpp:4778` (made `:4869`); bundle write `host_dock.mm:96-148` | `createDirectoryAtPath`, `copyfile`, `removexattr` (§1.6) | Directory part works; helper binary path is bundle-derived → §2.2 |

### 1.2 Drive C: creation

App mode does **not** create `~/Neo98/C` at plain startup: if `Ready(machine)` is
false the setup assistant runs instead (`neo98_host.cpp:1792-1817`), and the actual
tree is built by the bundled Python setup (`setup_win98.py` subprocess,
`host_setup.mm:635-639`, env `HOME` explicitly forwarded `:667`) or by an import copy
(`host_setup.mm:589-591`, folder made `:583`). The volume layer itself creates a
missing drive root with one `mkdir(root,0755)` (`tools/host_volume.h:245-262`,
mkdir `:254`) plus folder/layer `mkdir`s (`:373,1310,1973`; game-machine layers
`host_game_machine.h:682,704`). All plain GP-arg syscalls on host paths → **works**
under `tl` forwarding. The setup *subprocess* is the broken part (§2.2: wrong script
path), not C: creation itself.

### 1.3 Logs and crash reports

- `RedirectLog()` (`host_settings.h:410-431`): only when stdout is a char device and
  not a tty (Finder `/dev/null`), or `NEO98_LOG_TO_FILE=1`. It `fstat(1)`s
  (`:416-417`, `S_ISCHR` — a `stat`-family consumer, §4), makes the log dir
  (`:422`), renames `host-session.log → host-session.prev.log` (`:425`), `freopen`
  append (`:426`), `dup2` onto stderr (`:428`). Under `tl` from a terminal none of
  this fires (stdout is the tty); if it does fire, every call is plain forwarding.
  **Works.**
- `launch.log`: buffered pre-log lines flushed only in the no-machine path
  (`neo98_host.cpp:989-1007`). Plain `WriteText` → works.
- Crash reports: dir is passed on the rewritten command line as
  `--crash-report-dir <LogDir>/crash-reports` (`neo98_host.cpp:1297`, parsed `:2041`,
  default `"build/crash-reports"` `:277` — the default is CWD-relative and only used
  in dev mode). `CrashFiles::Write` mkdir-p's it (`tools/crash_report_files.h:39-42`)
  and `fopen(path,"wb")`s three files (`:106,114,124`). Docs agree:
  `~/Library/Logs/Neo98/crash-reports` (`README.md:120`). **Works** (note: if cwd is
  `/` the host `chdir`s to the log dir first, `neo98_host.cpp:1823`).

### 1.4 Locks (`flock`) — works, with one exec caveat

- **Single-instance per drive C:** `<DriveC>.host-lock` / `<DriveC>.host-open`
  (e.g. `~/Neo98/C.host-lock`) beside `C` and `C.registry`
  (`tools/host_single.h:2-17,63-64`). Acquire: `open(O_RDWR|O_CREAT|O_CLOEXEC,0644)`,
  `flock(LOCK_EX|LOCK_NB)`, pid text via `pwrite` (`:93-114`; `EWOULDBLOCK` → Running,
  `:96-103`). Hand-off: append `front|open PATH|game PATH` under `flock(LOCK_EX)`
  (`:148-160`); owner `stat`s size, reads+truncates under lock (`:164-199`, stat
  `:171`). Two acquire sites at startup: pre-check `neo98_host.cpp:1767-1771` and
  post-mount `:1885-1892`. All plain forwarding (fd ints, no buffers except the pid
  text) → **works**. `errno` checks (`EWOULDBLOCK`, `EEXIST` in `MakeDirectories`
  `host_settings.h:171`) rely on guest `___error()` resolving to the host errno cell —
  that is what generic forwarding gives you (guest `errno` macro calls host
  `___error`); flag as verify-once in F5, not a speculated breaker (`host_call.s`
  itself captures no errno).
- **Keep-across-restart:** `KeepAcrossExec()` clears `FD_CLOEXEC` and sets
  `NEO98_HOST_LOCK_KEPT=<fd>:<base>` (`host_single.h:33,134-143`); next image
  re-adopts by fd number + `F_GETFD` check (`:81-92`). This only survives a restart
  if the exec in F2 re-enters `tl` with fds inherited and host `environ` preserved —
  both true for a plain `execve` of `tl-run` (guest `setenv` already mutated host
  `environ`). **Works once F2 lands; dead today because the exec itself fails.**
- **Update lock:** `flock` SH/EX on `Contents/Info.plist` of the running package
  (`tools/host_update.h:304-322,376-408`), with `fstat`/`stat` inode+dev identity
  re-check (`:403-404`). Under `tl` today `Package()` is empty (bundle leak, §2.2) →
  `LockFile()` = `<empty>/Contents/Info.plist` relative nonsense → `open` fails →
  `InUse()<0` → `AtStart` returns early (`:395-396`). Fail-safe, and moot: updates
  are inert in non-release builds anyway (`Supported()` false, `:106-110`). **Not a
  startup breaker either way.**

### 1.5 `mmap` — no file-backed maps at startup

Grep of `tools/`+`src/` host code: the only startup-relevant `mmap`s are anonymous
reservations for the JIT engines (`tools/host_fex_cpu.cpp:495-525,561,638,664`,
`tools/host_arm64_cpu.cpp:129,292-293`, `src/x86_state.cpp:167`) — `PROT_NONE`
reservations with `MAP_FIXED` windows inside (contained). ISO images, the registry
journal and drive files are **never** mmap'ed: ISO is `open`+`lseek`+`pread`
(§1.6b), `HostVolume::CopyFile` is `open/read/write` (`host_volume.h:193-235`).
Under `tl`, guest `mmap` is intercepted (`hostcall.c:674-694`): strips `PROT_EXEC`
and `MAP_JIT`, guards `MAP_FIXED` against clobbering existing regions (contained
windows pass, `:678-691`), forwards, registers the region. Reservation+window
patterns are exactly the contained case. File-backed guest `mmap` (fd arg) forwards
through the same path. **Works** (JIT-window semantics are the JIT agents' brief;
FS-wise there is no backing-file exposure).

### 1.6 ISO/CD handling, `/tmp`, `copyfile`/`clonefile`/xattrs

**(a) Mounted CD-ROM at startup.** `settings.ini cdrom=` (`host_settings.h:83`) →
`AppCommandLine` checks `Exists` + (`.cue`/`.iso` or directory) and appends
`--cdrom <path>` (`neo98_host.cpp:1340-1345`). `HostCdImage::Image::Open`
(`tools/host_cd_image.h:46-67`): plain ISO → `AddFile` = `open(O_RDONLY)` + `lseek(
SEEK_END)` for size (`:210-221`); CUE → `fopen` cue, sibling files resolved against
the cue's folder (`:228-295`); sectors via `pread` (`:331-336`); writes return
write-protect (`:154-160`). No mmap, no ioctl, no `/dev` nodes. **Works** under
plain forwarding. (Finder-mounted images are recognised via `statfs`
`f_mntfromname` in `tools/host_devices/macos.mm:44-55` — §4.)

**(b) Setup ISO.** Chosen/dropped in the assistant (`host_setup.mm:492-496,598-605`),
passed as `--iso` to the setup Python (`:635-639`). The path handling is fine; the
*script* path is bundle-derived → §2.2.

**(c) `/tmp` uses.** Exactly two in app code:
- DOS-core copy: `$TMPDIR/neo98-dos-core-<pid>-<slot>.dylib`, fallback `/tmp`
  (`tools/host_dos_vm.cpp:166-173`). `getenv("TMPDIR")` → host env → works.
- Setup preview: `[NSTemporaryDirectory() <UUID>]/live.png`, mode 0700, removed on
  stop (`host_setup.mm:628-632,750`). `NSTemporaryDirectory` is a host Foundation
  call via the `objc_msgSend` bridge (`hostcall.c:718-720` → `try_msgsend`): under
  `tl` the *host* Foundation answers for the `tl-run` process, whose temp dir is the
  user's `$TMPDIR` — bundle-independent. **Works.** (No `mkstemp`/`/tmp` literals in
  app startup; test-harness hits excluded.)

**(d) `copyfile` / `clonefile` / xattrs — the only three.**
- `copyfile(library, copy, NULL, COPYFILE_DATA)` for the DOS core
  (`host_dos_vm.cpp:173`), then `dlopen(copy)` + `unlink` (`:188-189`).
- `copyfile(from, to, NULL, COPYFILE_DATA|COPYFILE_EXCL)` +
  `removexattr(to,"com.apple.quarantine",0)` for the dock helper/icon
  (`tools/host_dock.mm:86-91,145`). Comment explains why: bytes only, no quarantine
  inheritance (`:81-85`).
- `clonefile(from,to,0)` APFS block-clone in `HostVolume::CopyFile`
  (`host_volume.h:193-202`), falling back to byte copy (`:203-235`).

Grep: **zero** `getxattr/setxattr/listxattr/getattrlist/setattrlist` in Neo98 app
code (`src/`+`tools/`, C++ only). Finder metadata (`.DS_Store`, `._*` AppleDouble,
resource forks) is explicitly *skipped*, not read (`tools/legacy_data.h:27-36`
`IsMetadata/IsMacMetadata`); guest file identity lives in `.neo98-index` sidecar
records (`host_single.h:4-6`), not xattrs. Under `tl` all three calls are plain
GP-arg forwards with guest-string pointers (host-mapped VAs, §4): `copyfile`'s
`copyfile_state_t` is `NULL` in both call sites, flags are immediates, no struct is
ever marshalled. `dlopen` of the copied arm64 DOS core is the *new* guest-load
intercept's job (`hostcall.c:795-825`: resolves the path, loads it as a guest image
via `guest_load_image_at_runtime`, returns a tagged handle) rather than the host
kernel's — correct shape, and the reason the copy-to-temp dance exists at all
(same-path re-dlopen aliasing, `host_dos_vm.cpp:119-124`). **Works in principle;**
DOS-core *discovery* is bundle-derived → §2.2.

### 1.7 Foundation/ObjC path helpers used at startup

- `NSTemporaryDirectory()` — §1.6c. Works (host answer, user-correct).
- `NSSearchPathForDirectoriesInDomains(NSDesktopDirectory,…)` for the game-machine
  default folder (`tools/host_game_menu.mm:399`): host Foundation resolves from the
  real user home/passwd, bundle-independent. Works.
- `NSFileManager` directory create/list/remove (`host_setup.mm:90-94,629-631,750`;
  `host_dock.mm:99-104`): host objects via `objc_msgSend` bridge; paths are absolute
  guest strings in host-mapped memory. Works.
- `NSTask` launch of setup Python (`host_setup.mm:653-710`): `executableURL` =
  `SetupPython()` (bundle-derived, §2.2), env includes `HOME` (`:667`). `NSTask`
  under `tl` is a host AppKit object spawning a *host* child — the arm64
  toolkit Python it would spawn is itself an exec-identity problem (F2 scope note),
  but today it never gets that far: the script path is already wrong (§2.2).

---

## 2. Bundle identity — the deep dive

### 2.1 How Neo98 finds its bundle (no `CFBundle` anywhere in the core)

`HostSettings::Executable()` (`host_settings.h:358-373`):

```cpp
uint32_t size = sizeof raw;
if (_NSGetExecutablePath(raw, &size)) return std::string();
char real[PATH_MAX];
return realpath(raw, real) ? real : raw;   // links resolved
```

`BundleContents()` (`:379-386`) is purely lexical: if `Parent(Executable())` ends in
`/MacOS`, the bundle `Contents` is its parent, else **empty**. Everything
bundle-relative keys off that:

| Consumer | Anchor | Bundle path it wants |
|---|---|---|
| `Resource(name)` → `Contents/Resources/<name>`, else `<checkout>/generated/<name>` | `host_settings.h:389-395` | `Neo98.icns` fallback (`host_game_machine.h:523`, `neo98_host.cpp:4780`) |
| `BundledDosCore()` → `Contents/Frameworks/libdosbox-pure.dylib` | `host_settings.h:398-405`; also exe-relative candidates `../Frameworks/…` in `host_dos_vm.cpp:131-144` | DOS engine (not Win98 boot) |
| Setup toolkit → `Contents/Resources/toolkit` | `host_setup.mm:32-43` | qemu/mtools/cabextract/tesseract/python for ISO install |
| Setup scripts → `Contents/Resources/setup/tools/<name>` | `host_setup.mm:98-105` | `setup_win98.py`, `win98_import.py` |
| Update machinery → `Contents/Resources/release.json`, `…/toolkit/python/bin/python3`, package = parent of `Contents` | `host_update.h:53-88` | release builds only |
| State layout → `<exe>.layout`, `<exe-dir>/.state-layouts/<uuid>.layout`, `<exe-dir>/../Resources/<exe>.layout` | `host_state.h:56-105` (own `_NSGetExecutablePath` at `:64`, realpath `:72`) | save-state field tables (`mac_app.py:466-468` ships `Resources/Neo98.layout`) |
| Dock helper → `Parent(Executable())/neo98-dock-helper` | `neo98_host.cpp:4779` | seamless-mode per-program Dock icons |
| Finder-launch reading gates | `neo98_host.cpp:1049,1378` (`!BundleContents().empty()`) | Apple-event document intake |
| `restart_program = Executable()` | `neo98_host.cpp:1787` (+ launcher override `:1790-1791`) | **every** restart/reboot exec (§3/F2) |

Bundle layout produced by `tools/mac_app.py:451-456,458,466-505`:
`Neo98.app/Contents/{MacOS/Neo98, Frameworks/libdosbox-pure.dylib + SDL…, Resources/
{Neo98.layout, Neo98.icns, setup/tools/…, toolkit/…, release.json}, Info.plist}`
with `CFBundleExecutable = Neo98`, identifier `at.andreas-horvath.neo98`
(`mac_app.py:354-389`). Note the *checkout*layout is a first-class citizen:
`BundleContents()` empty is the expected state for `build/native-app/neo98-host`,
with `…/generated/` and `ROOT/tools/` fallbacks (`host_settings.h:387-395`,
`host_setup.mm:96-105`). **Any `tl` fix must preserve this**: return the true guest
exe path and let Neo98's own lexical logic decide; do not synthesize a bundle for
bare binaries (F4).

### 2.2 What happens today under `tl` (fake dead → host answers `tl-run`)

`Executable()` returns `realpath("/…/TranslationLayer/tl-run")`. `Parent()` =
`TranslationLayer`, which does not end in `/MacOS` → `BundleContents()` empty →
checkout fallbacks computed from the *wrong root* (`Parent³(Executable())`):

- `Resource("Neo98.icns")` → `<project>/generated/Neo98.icns` — missing; icon
  fallbacks degrade silently (`Exists` guards). Cosmetic.
- `Toolkit()` → `<Documents>/build/setup-toolkit` — missing → `SetupPython()` =
  `/usr/bin/python3`, `ToolDirectories()` = Homebrew only (`host_setup.mm:49-67`).
  Install then needs system qemu/mtools/cabextract/tesseract; the assistant reports
  them missing on a stock Mac. **Setup-path breaker.**
- `SetupScript()` → `<Documents>/tools/setup_win98.py` — missing → the `NSTask`
  Python launch (`host_setup.mm:635-639,659-698`) runs a nonexistent script and the
  install/import fails immediately. **Setup-path breaker (the hard one).**
- `BundledDosCore()` empty → `main` doesn't set `NEO98_DOSBOX_CORE`
  (`neo98_host.cpp:1692-1693`) → `LoadDosCore` uses the compiled-in relative default
  `build/dosbox-pure-host/lib/libdosbox-pure.dylib` (`host_dos_vm.cpp:49-50,165`) →
  `copyfile` fails unless cwd happens to be the checkout. DOS games only; Win98 boot
  unaffected.
- `HostState::Layout()` → looks for `tl-run.layout` beside `tl-run`, then
  `../Resources/tl-run.layout` → not found → **no save states** (explicitly a
  graceful degradation, `host_state.h:106-112`; also saves the UUID-keyed path
  `.state-layouts/` at `:93`).
- `HostUpdate` → `ReleaseFile()` empty → `Supported()` false → inert (§1.4).
  Graceful.
- Dock helper path → `TranslationLayer/neo98-dock-helper` (missing) → seamless Dock
  helpers can't spawn; main window path unaffected.
- Finder-launch gates (`neo98_host.cpp:1049,1378`) → false → `open program.exe`
  Apple events not read at launch. Degradation (CLI path still works).

### 2.3 The actual `CFBundle`/`NSBundle` uses — all guarded, none load-bearing

Grep for `CFBundleGetMainBundle|CFBundleCopy|NSBundle|mainBundle` over
`src/`+`tools/` C++/ObjC++ gives exactly three runtime sites (plus plist *writing*
in `mac_app.py:354-389`, `host_dock.mm:115-127`, `host_game_machine.h:507-514`):

1. `ClaimFileTypes()` (`host_setup.mm:148-163`): `NSBundle.mainBundle.bundleURL`;
   bails unless extension is `app` **and** `bundleIdentifier` non-nil (`:150-152`).
   Under `tl` the host bundle is `tl-run`'s (non-bundled ⇒ identifier nil) → silent
   no-op: Neo98 just doesn't claim `.exe/.com/.scr`. Degradation, not a break.
2. `InstallService()` Finder service (`host_game_menu.mm:234-251`): requires
   `bundleIdentifier == "at.andreas-horvath.neo98"` (`:242`) → false under `tl` →
   "Open as game machine" context-menu service never registers. Degradation.
3. `ApplicationName(&bundle)` (`host_game_menu.mm:453-461`): `*bundle =
   mainBundle.bundlePath` — only consumer is a log line + a launcher-currency check
   that itself uses `Executable()` (`neo98_host.cpp:2374-2381`). Cosmetic.
   (`host_dock_helper.mm:118` reads `infoDictionary[CFBundleName]` with a
   `processName` fallback, but that's the separate *native* helper binary
   (`mac_app.py:474-477`), not guest code under `tl`.)

There is **no guest `CFBundleGetMainBundle` intercept in `tl` at all** (grep of
`src/`: zero hits; the only CoreFoundation use is `dlopen`ing it for
`NSGetSizeAndAlignment` in the ObjC bridge, `hostcall.c:233`). Guest calls would
resolve to host functions and describe `tl-run` — but per above, Neo98's own code
never makes the call, and the three `NSBundle` sites fail safe. **Conclusion:
`CFBundle` impersonation is not required for Neo98 startup.** It becomes relevant
only if a guest *library* (bundled SDL/AppKit internally) does resource lookup via
the main bundle — unproven for Neo98 (no `SDL_GetBasePath/GetPrefPath` uses in
Neo98 code, grep zero) — hence F4 is deferred/conditional, with a design ready.

### 2.4 `tl` side: why the fakes are dead, and the one that works

- `resolve_symbol` strips one `_` (`hostcall.c:70`) and caches under the stripped
  name (`:71,114`). Mach-O undefined symbols carry the C name with the Mach-O `_`
  prefix, so `_NSGetExecutablePath` (C) is stored as `__NSGetExecutablePath`
  (Mach-O) → `_NSGetExecutablePath` (stored). Dispatch compares `"NSGetExecutablePath"`
  (`hostcall.c:558`), `"dyld_get_image_name"` (`:565`), `"dyld_get_image_header"`
  (`:569`), `"dyld_get_image_vmaddr_slide"` (`:573`), `"dyld_image_count"` (`:577`)
  — all dead. `proc_pidpath` (`:581`) matches because stripping lands exactly.
  Probe-verified in `agents-next/41-execpath-spawn.md:51-73`.
- Dispatch is reached for every host import: `interp.c:76-92`
  (`import_name_for_pc` → `host_call_dispatch`), and `host_call_dispatch` itself ends
  in the generic forward (`hostcall.c:880-884`) — so a miss is silent misdirection,
  not a stub-0. Worst kind for startup: everything "works" with `tl-run`'s identity.
- What the fakes would serve if they fired: `g_guest_exec_path`, set to
  `realpath(path)` in `run_mode` (`main.c:111`), where `path` was already rewritten
  by `resolve_app_path` (`main.c:196-198`): passing `Neo98.app` (or its
  `Contents/MacOS/Neo98`) yields argv[0]/exec path = `…/Neo98.app/Contents/MacOS/Neo98`
  — exactly what `BundleContents()` needs. Two nits vs native semantics (see
  `agents-next/41` §1.1/§2): (a) `_NSGetExecutablePath` natively preserves symlinks
  (game-machine launcher links!), `realpath` resolves them — Neo98's consumers mostly
  `realpath`/`canonical` the result anyway (`host_settings.h:372`,
  `host_dos_vm.cpp:137`), except `HostUpdate::Continue` which deliberately execs the
  unresolved launcher path (`host_update.h:329-332`); (b) the fake writes
  `*size = need` (incl. NUL) on success (`hostcall.c:562`) where native leaves
  `*bufsize` unchanged — Neo98 passes `PATH_MAX` buffers and checks only the return
  (`host_settings.h:361-365`), harmless today.
- `dyld_image_count` advertises `1+g_dep_images_count` (`hostcall.c:577-579`) while
  name/header/slide return `NULL/0` for index > 0 — inconsistent, but Neo98 host
  code never enumerates dyld images (grep: no `_dyld_get_image_name` uses outside
  SDL internals). Leave to `agents-next/22`; note only.

---

## 3. The companion `exec` problem (why F1 alone is not enough)

Neo98 restarts itself in-process-image style three times, all via
`HostSettings::Executable()`:

- after the setup assistant succeeds: `execv(restart_program, again)` —
  `neo98_host.cpp:1787,1808-1817` (kept-lock protocol, §1.4);
- after a failed state load: `:2497-2501`;
- on every guest reboot (Windows Setup restarts several times): `:6938-6944`.

Plus adjacent spawns keyed on `Executable()`: game-machine launcher spawn
(fork+`execve`, `host_game_machine.h:788-806`; `posix_spawn` variant `:563`), update
`Continue` (`host_update.h:357`), launcher-bundle `spielmaschine` symlink targets
(`host_game_machine.h:493-514`).

Under `tl` today each `execv` is a generic forward: the kernel execs the *returned*
program path (`tl-run`, wrong identity) with an argv whose pointers are guest
VAs that happen to be valid host VAs at exec time (guest regions are host-mapped,
§4) — so the child `tl-run` starts, reads `argv[1]` (a guest flag like `--machine`
or `-`) as its guest path, and exits 126 (`main.c:195-208,107`). In dev mode
(`restart_program` empty → `execv(real_argv[0])`) it instead execs the arm64 guest
binary natively → `EBADARCH`. Either way: no restart, no setup completion, no
reboot. Any bundle fix that doesn't also intercept exec (F2) leaves the
setup/reboot cycle broken — the identity leak and the exec leak are one mechanism
(`agents-next/41` verdict, §1).

---

## 4. `stat` family: what Neo98 uses, what `tl` remaps, verdicts

`tl` resolve-time remap (`hostcall.c:86-91`): `stat/fstat/lstat/fstatat` (+`*64`
spellings) → `*$INODE64`; `statfs/fstatfs/getfsstat` → `*$INODE64`. No dispatch-level
struct translation — correctness rests on the `$INODE64` layouts being
arch-identical (x86_64 host vs arm64 guest). Prior verification:
`agents-next/20-statfs-mechanics.md` (statfs 2168 B layout identical, sentinel
probes) and the stat equivalent in `agents-node/18` §3; residual "assumed, not
proven" caveat at `agents-next/49-node-version-checklist.md:82`. Neo98-specific
usage:

| Call | Neo98 startup use | `tl` handling | Verdict |
|---|---|---|---|
| `stat/lstat` | `Exists/IsDirectory` (`host_settings.h:154-163`), drive/folder probes (`host_volume.h:252,555,1014,1939,2111`), settings/log existence everywhere | remapped to `$INODE64` | **Works** (fields read: `st_mode` incl. `S_ISDIR/REG` + perm bits `&0777`, `st_size`, `st_ino`, `st_dev`) |
| `fstat` | stdout char-dev test (`host_settings.h:416-417`), `CopyFile` mode (`host_volume.h:205,216,229`), update-lock identity (`host_update.h:404`) | remapped | **Works** |
| `fstatat` (+`AT_SYMLINK_NOFOLLOW`) | via `std::filesystem` (`exists/is_directory/canonical` in `host_settings.h`, `legacy_data.h:38-60`, `host_dos_vm.cpp:137`) — guest libc++ imports, resolved same way | remapped (`hostcall.c:88-89`) | **Works**; dirfd is a host fd int passed through |
| `st_mtimespec` | guest file times (`host_volume.h:742-755,1941-1944`) | `$INODE64` layout has `timespec` at same offset both arches (per agent-18 probing) | **Works**; include one field-offset assert in F5 fixture |
| `statvfs` | `Space()` free-space for drive C:/layers (`host_volume.h:614-618,1700-1709`) — reads `f_blocks/f_frsize/f_bavail` | **not** remapped — correct: `struct statvfs` is 64 B, arch-identical, no `$INODE64` variant exists (`agents-next/20:93,172`) | **Works** via plain forwarding into guest buffer |
| `statfs` | only Finder-mounted-image detection: `f_mntfromname` prefix `/dev/` (`host_devices/macos.mm:44-55`) | remapped to `statfs$INODE64`; 2168 B layout + `f_mntfromname` offset arch-identical (agent-20 §3) | **Works**; non-load-bearing (CD also mountable by path) |
| `getfsstat/getmntinfo` | **not used** anywhere in Neo98 host code (grep zero) | remapped anyway | Moot |
| `opendir/readdir` | drive-folder scans (`host_volume.h:1072-1083,1229-1247`), setup folder probes (`host_setup.mm:165-220`), savestate/game listings — **only `d_name` is ever read** (grep: all `entry->d_name` sites) | no `opendir` remap; `readdir` translator rewrites kernel entries (`d_name@8`) to arm64 dirent64 (`d_name@21`, reclen@16, namlen@18, type@20) when kernel layout detected (`hostcall.c:761-793`) | **Works today via translator**; add `opendir$INODE64` remap (F3) so the pass-through path is the norm. Caveats: translator buffer is per-DIR static, never freed, memset outside its lock (`:772-792`) — fine for Neo98's immediate-copy `d_name` consumers on one thread, fragile in general |
| `realpath/canonical/readlink` | `Executable()` (`host_settings.h:372`), `HostSingle::Base` (`host_single.h:48-62`), launcher currency (`HostGameMachine::LauncherCurrent`, `neo98_host.cpp:1234`) | plain forwarding (strings only, no structs) | **Works** |

Missing-remap residuals that do **not** touch Neo98 startup (for completeness):
`$UNIX2003`/`$NOCANCEL` suffix-stripped retry and `getmntinfo_r_np` family
(`agents-next/20` §6, `agents-next/50:42`) — Neo98 imports none of them; if a guest
libc++ `std::filesystem` path imports `stat$INODE64` *directly*, resolution finds it
verbatim on the host (`hostcall.c:94-100` candidate list) — works.

**Why generic forwarding works at all:** guest regions are real host mappings
(loader `add_region` on mmap'ed segments, `main.c:120-124` stack, `hostcall.c:692-693`
mmap registration), so a host `open(const char* guest_ptr, …)` dereferences the
guest string directly; buffers (`stat`, `statvfs`, `pread` targets) are written in
place. Variadic `open(mode)`/`openat` stack-mode args are handled by the generic
variadic path (`hostcall.c:7-17` table has `open:2, openat:3`; stack-slot copy
`:868-879`). The failure mode is never FS mechanics — it is *identity* (§2) and
*re-entry* (§3).

---

## 5. Minimal `tl` fix spec (ordered; F1+F2 are the startup unblockers)

### F1 — make the existing fakes fire (5 lines, `hostcall.c:558-589`)

Accept the stored (single-underscore) spellings alongside the current ones, mirroring
the existing dual-check for `_tlv_bootstrap` (`hostcall.c:611`):

```c
if(!strcmp(name,"NSGetExecutablePath") || !strcmp(name,"_NSGetExecutablePath")){ … }
if(!strcmp(name,"dyld_get_image_name") || !strcmp(name,"_dyld_get_image_name")){ … }
/* …header, vmaddr_slide, image_count likewise… */
```

Do **not** change `resolve_symbol`'s stripping (the stored name is also the
`dlsym` cache key, `hostcall.c:71,114` — canonicalizing there risks every other
import). Tidies in the same pass: on success leave `*szp` unchanged (native
semantics) instead of `*szp=need` (`hostcall.c:562`); serve index-0 only and clamp
`dyld_image_count` to 1 when `g_dep_images_count==0`… rather, leave count as-is for
now (Neo98 doesn't enumerate) and let `agents-next/22` own the registry.
No env override needed for the `.app` case: `g_guest_exec_path` already is
`…/Neo98.app/Contents/MacOS/Neo98` via `resolve_app_path` (`main.c:80-99,196-198`).

### F2 — exec re-entry for the guest image (scoped intercept)

In `host_call_dispatch`, before the generic tail (`hostcall.c:880`), intercept
`execv/execve/execl/execle/execlp/posix_spawn` (fork+exec child reduces to
`execve`):

1. Read the guest program path string (reuse `dl_read_guest_str` pattern,
   `hostcall.c:552-556`) and the guest argv/envp arrays (guest pointers into
   host-mapped regions — readable host-side at call time).
2. Classify: target is the guest image if it string-equals `g_guest_exec_path`, or
   equals `realpath(g_guest_exec_path)`, or resolves (host `realpath`) to it — this
   covers `restart_program` (= `Executable()` result) and the unresolved launcher
   symlink form. (General "any arm64 Mach-O" classification is
   `agents-next/41` §5; out of scope here.)
3. Re-enter: `execve(g_host_tl_path, [g_host_tl_path, guest_path, argv[1..]],
   envp)` where `g_host_tl_path` is captured once at `tl` startup via the *real*
   `_NSGetExecutablePath` in `main.c` before any guest runs (host code, unaffected
   by F1). Guest argv[0] semantics preserved (`main.c:207-208` makes the child's
   guest argv0 = `guest_path`).
4. Lock protocol survives for free: `KeepAcrossExec` already cleared `FD_CLOEXEC`
   on the lock fd and set `NEO98_HOST_LOCK_KEPT` in host `environ` (§1.4) — both
   inherited across the re-exec; the new image's guest re-adopts via
   `host_single.h:81-92`. No `tl` state needs carrying (envp snapshot at
   `main.c:126-144` re-copies the then-current host `environ`).
5. Non-guest targets (host binaries, e.g. toolkit python once F1 makes `Python()`
   real again — note: arm64 toolkit python exec'd natively on x86_64 still fails
   `EBADARCH`; that spawn is update-only and inert in dev builds, flag for the
   update agent, not F2) fall through to the generic host call unchanged.

### F3 — `opendir` remap (1 row + keep translator)

Add `{"opendir","opendir$INODE64"}` to the remap table (`hostcall.c:86-91`).
With `$INODE64` DIRs, host `readdir` returns dirent64-layout entries
(`d_name@21`); the translator's kernel-detection (`hostcall.c:770`) then passes the
host buffer through untouched — intended. Keep the translator as fallback for any
plain-`opendir` DIRs (host-lib internal `DIR*`s passed back by guest code).
Verify with the F5 fixture (both spellings, names with/without dotfiles).

### F4 — (deferred, design-ready) `CFBundle` impersonation via `TL_GUEST_BUNDLE`

Only if a guest library proves to need it (§2.3: Neo98 itself doesn't). Design:

- Derive once at startup: if `TL_GUEST_BUNDLE` env set → use it; else walk up from
  `g_guest_exec_path`: `…/<X>.app/Contents/MacOS/<exe>` → bundle `…/<X>.app`;
  otherwise **no bundle** (bare-binary/checkout layout — must not synthesize, §2.1).
- Intercept `CFBundleGetMainBundle` → `CFBundleCreate(kCFAllocatorDefault,
  CFURLCreateFromFileSystemRepresentation(…bundle…))`, cached singleton.
- `NSBundle.mainBundle` is an ObjC class method, not a C call: intercept in
  `try_msgsend` (`hostcall.c:266ff`): if receiver is the host `NSBundle` class and
  sel is `mainBundle`, return `[NSBundle bundleWithPath:derived]` (host allocation
  via the existing objc runtime plumbing, `hostcall.c:217-229`). This is the only
  way the three guarded sites (§2.3) flip from degrade to active — and note
  `InstallService` flipping on is a *behavior* change (Finder service registration)
  that should stay opt-in until tested.

Explicitly **not** in F4: an env override that rewrites `_NSGetExecutablePath`'s
answer. F1 returning the true guest path is sufficient and layout-faithful;
`TL_GUEST_BUNDLE` only names a bundle object for `CFBundle` queries.

### F5 — verification fixtures (small, targeted)

1. Native-semantics probe (reuse `agents-next/41` §9.1 C probe): arm64 binary in a
   fake `Contents/MacOS/` layout, invoked via symlink and via `.app` dir; assert
   `_NSGetExecutablePath`/`_dyld_get_image_name(0)`/`proc_pidpath` all return the
   guest path (not `tl-run`), count consistent for index 0.
2. Neo98-lexical probe: same binary asserts `Parent(exe)` ends `/MacOS` →
   `BundleContents` = `…/Contents`, `Resource("setup/tools/setup_win98.py")`
   exists — i.e. replay `host_settings.h:379-395` arithmetic host-side.
3. Exec-loop probe: guest `execv(exe_path_from__NSGetExecutablePath)` ×2 with a
   counter env var; assert completion and that a `flock` held with
   `FD_CLOEXEC`-cleared fd + `env=fd:base` is re-adopted (the
   `NEO98_HOST_LOCK_KEPT` dance).
4. Dir-scan fixture: `opendir/readdir` over a mixed-case/dotfile dir, `d_name`
   equality vs host `ls`; plus `stat` field offsets (`st_mode/st_ino/st_size/
   st_mtimespec.tv_sec`) vs a host-compiled twin — closes the §4 "assumed" caveat
   for the fields Neo98 reads.
5. End-to-end smoke (manual, needs a built `Neo98.app`): `tl-run Neo98.app`
   with `TL_TRACE_IMPORTS=1` → first import lines show `_NSGetExecutablePath`
   dispatch hits (no generic-forward line for it), assistant finds
   `Resources/setup/tools/setup_win98.py`, install proceeds past script launch;
   reboot during setup re-enters `tl` instead of exiting 126.

---

## 6. Non-issues (checked, do not "fix")

- **No `NSHomeDirectory`/`NSApplicationSupportDirectory` in Neo98** — `HOME` env
  only (`host_settings.h:107`). No passwd-database home lookup to impersonate.
- **No `CFBundleGetMainBundle`/`CFBundleCopy*` in Neo98 `src/`+`tools/` C++** —
  bundle derivation is lexical via `_NSGetExecutablePath` (§2.1). `tl`'s missing
  `CFBundle` intercept is therefore not a Neo98 startup issue (§2.3/F4).
- **No `SDL_GetBasePath`/`SDL_GetPrefPath`** in Neo98 code — SDL cocoa internals run
  as host/guest libraries under their own agents' briefs.
- **No xattr reads/writes** beyond quarantine removal on files Neo98 itself just
  copied (`host_dock.mm:89,145`); no Finder-metadata fidelity needed (§1.6d).
- **No file-backed `mmap`** of ISO/disk/registry at startup (§1.5).
- **`getxattr`-style `$UNIX2003` variants, `getmntinfo_r_np`, `statfs_ext`** —
  unused by Neo98; remap gaps there are other agents' scope.
- **Lock files, settings save (tmp+rename), log rotation (rename+freopen)** — all
  plain forwarding, zero `tl` changes needed (§1.1, §1.3, §1.4).
- **`NEO98_SETTINGS_DIR`/`NEO98_LOG_DIR` overrides** (`host_settings.h:113,127`) —
  the supported test isolation knobs; with them set, even a *broken* bundle
  identity boots an installed machine fine in dev mode (`EXE FONT` args bypass
  app-mode bundle logic entirely, `neo98_host.cpp:1694,1829-1834`) — useful for
  bring-up testing before F1/F2 land.
