# Neo98 minimal start without a Win98 install — agent 10 (Win98 assets)

Host: Intel x86_64, macOS 15.8.5 (24H350). Neo98 source: `/tmp/neo98`
(read-only). Scratch: `/tmp/neo98-a10` (search log, tl probe logs, empty
scratch HOMEs). Amdora `tl` in the project root. No pirated ISO was
downloaded; nothing in `/tmp/neo98` or the Amdora sources was modified.

## Verdict (up front)

- **On Apple Silicon, the release app needs _nothing_ from the user to open
  a useful window.** With no machine folder set up, `Neo98.app` shows the
  setup assistant (`tools/host_setup.mm`, `HostSetup::RunAssistant`)
  immediately: empty ISO field, empty 25-char key field, install location
  prefilled with `~/Neo98`. A CD is only demanded when you click **Install**
  (or a key when the tools are present). **Use existing installation…**
  needs no CD and no key, only a copied drive C:.
- **Under current `tl` on this Intel Mac, that assistant is unreachable.**
  Empirically (this agent, §7): `tl-run …/MacOS/Neo98` — with no args _and_
  with `--help` — loads, binds and runs all guest initializers, then dies
  in sdl2-compat's first SDL call: its `dlopen` of the arm64 `libSDL3.dylib`
  goes to the host loader, fails on architecture, and sdl2-compat pops a
  modal `NSAlert` (“SDL Dynamic API Failure!”) that either blocks forever
  in `runModal` or ends in `abort()` (SIGABRT). No Neo98 window, no
  assistant, no output on stdout, no `settings.ini` written. This is
  agent 01's wall (§8/§9 of `01-release-dmg.md`), reproduced independently.
- **No single-program back door.** Every supported path — release app,
  `neo98.py run --exe/--app`, Finder double-click, SDK ARM64 samples —
  requires a ready machine folder (a full Win98 C: tree) before any guest
  program starts. The dev/test fixture runners that seed a lone `.exe`
  into a RAM volume still mount a pristine Win98 copy in practice, and
  the release host reads its USER32/GDI/KERNEL32 tables, registry hives
  and system font out of C: at startup and exits (11) without them.
- **Generated `build/generated/*` assets are a build-time, dev/test-only
  thing.** The release host is compiled with `NEO98_RUNTIME_CONTENT` +
  `NEO98_NO_REGISTRY_IMAGE` precisely so those headers are _not_ linked
  (`tools/check_release_embedded.py` FORBIDDEN list is enforced by
  `release_dependencies()` in `tools/native_app.py`). The `.app` bundle
  ships no Win98-derived header, font or registry image. Missing assets
  at runtime therefore means “missing/incomplete C:”, not “missing
  header” — except in a source checkout, where missing
  `build/generated/*.h` is a compile error (counted `NEEDS-WIN98` by
  `tools/test_public.py`).

## 1. What exists on this machine (bounded search)

Commands (full log: `/tmp/neo98-a10/search/bounded.txt`):

```sh
find /Users/lucy -maxdepth 4 -iname '*.iso' -print
find /Users/lucy -maxdepth 4 -iname '*win98*' -print
find /Users/lucy -maxdepth 4 -iname '*.7z' -print
find /Users/lucy -maxdepth 4 -iname '*neo98*' -print
find /tmp -maxdepth 4 -iname '*.iso' / '*win98*'   # none
find /Users/lucy -maxdepth 6 -iname 'EXPLORER.EXE' -print   # none
find /Users/lucy -maxdepth 6 -iname 'SYSTEM.DAT' -print     # none
ls -ld ~/Neo98 "~/Windows 98" ~/Library/Application\ Support/Neo98
```

Result: **no Windows 98 asset of any kind.**

| Location | What it actually is |
|---|---|
| `~/.Trash/install80.iso` (794 MB) | `ISO 9660 'OpenBSD/amd64 8.0 Install CD'` (`file`, `hdiutil imageinfo`) — not Win98 |
| `~/Downloads/FreeBSD-15.2-RELEASE-amd64-bootonly.iso` | FreeBSD bootonly ISO |
| `~/Library/Application Support/NixOS Disk/alpine-virt-3.25.1-x86_64.iso` | Alpine virt ISO |
| `*.7z`, `*win98*` under `/Users/lucy` (≤ depth 4) | **nothing** |
| `~/Neo98`, `~/Windows 98`, `~/Library/Application Support/Neo98`, `~/Library/Logs/Neo98` | **do not exist** (no machine, no settings) |
| Copied C: (`EXPLORER.EXE`/`SYSTEM.DAT` ≤ depth 6) | **nothing** |
| `~/Downloads/Neo98.dmg` (30 MB, sha256 `27961839…90`) | Neo98 v0.2.36 release DMG (same hash as agent 01's `/tmp/neo98-a01/Neo98.dmg`) |
| `/tmp/neo98-run/Neo98.app` | agent 02's extraction of that DMG (used for the tl probe in §7) |
| `/tmp/neo98` | source checkout, **no `build/` directory** (nothing built, no `win98-c`, no `build/generated`) |

So the user must supply Win98 themselves (§6); there is nothing to
“Use existing installation…” from, and no local ISO to point the
assistant at. This matches the task's expectation.

## 2. Minimal state to start: the setup assistant with no CD

### 2.1 Release app (AppMode) — opens with empty fields

`tools/neo98_host.cpp` `main()`: started with no `EXE FONT` pair
(`HostSettings::AppMode`: `argc < 2 || argv[1][0] == '-'`,
`tools/host_settings.h:408`), after `--help`/update/game-machine
handling and `HostSettings::Load`, it checks (line 1792):

```cpp
if (game_machine_folder.empty() && !HostSettings::Ready(machine)) {
    settings.machine = machine;
    if (!HostSetup::RunAssistant(settings)) return 0;   // quit → exit 0
    … execv(restart_program, …)                          // re-exec with machine
}
```

`HostSettings::Ready(machine)` (`host_settings.h:188-191`) is exactly
“`<machine>/C/.neo98-setup.json` exists” (the done-marker `setup`
writes last; `tools/win98_c.py:41,68-74`).

`RunAssistant` (`tools/host_setup.mm:881-938`) builds the window
unconditionally (`build:`, lines 324-411) — **no CD, key, folder or
even tools are required merely to show it:**

- Window “Set up Neo98”, 600×500, title “Install Windows 98”, subtitle
  “Install from an English Windows 98 SE full-version ISO, ZIP or 7z.
  To run the Windows of an old PC, choose the copy of its drive C: with
  ‘Use existing installation…’.”
- ISO field: empty, placeholder “ISO, ZIP or 7z file”, with **Choose…**
  (`NSOpenPanel`, any file) and drag-and-drop of a file onto the window.
- Product key field: empty, placeholder “25-character product key”,
  monospaced, auto-formatted `XXXXX-XXXXX-…` (`NEO98ProductKeyFormatter`).
- Install location: prefilled with `FreeDefaultMachine()` =
  `~/Neo98` (`~/Windows 98` if `~/Neo98` is occupied by something else,
  lines 177-185), with **Choose…** (directory panel).
- Checkbox “Open Windows programs with Neo98” (claims `.exe/.com/.scr`
  on success, `ClaimFileTypes()`).
- Buttons: **Use existing installation…**, **Quit**, **Install** (⏎).
- One asynchronous check: `checkTools()` looks for
  `qemu-system-i386 mformat mcopy mdel mmd mdir cabextract tesseract`
  in the bundled toolkit (`Contents/Resources/toolkit/bin`, release)
  or `/opt/homebrew/bin:/usr/local/bin`, else shows red
  “Missing: …” + a **Check again** button and prints
  `NEO98 WIZARD tools missing: …; brew install qemu mtools cabextract tesseract`.
  In the release bundle the toolkit is present, so it reads
  “Ready to install.” / `NEO98 WIZARD tools ok`. Missing tools do
  **not** hide the window; they only block Install (below).
- Menu bar while the assistant runs: Neo98 → Quit Neo98 (⌘Q), Edit
  (cut/copy/paste/select-all for the fields). That is the whole UI.

Requirements are enforced **at Install click** (`install:`, lines
593-650), in order, each with an inline red message and no state change:

1. If the install folder itself already holds a Windows
   (`HoldsWindows`, §2.2) → diverted to the existing-install import.
2. ISO path must exist (file or dropped): “Choose a Windows 98 SE
   ISO, ZIP or 7z file.”
3. Folder must be absolute: “Choose an install location.”
4. If the folder is already `Ready` → diverted to existing.
5. If no installed disk is waiting (`InstalledDiskWaiting()`:
   `<settings>/setup/*/state.json` from an interrupted install) and
   tools are missing → “Some required tools are missing. Run in
   Terminal: brew install qemu mtools cabextract tesseract, then
   click “Check again”.”
6. If not waiting and `!KeyLooksRight` (exactly 25 alphanumeric
   chars ignoring `-`/space) → “Enter the 25-character product key.”

Only then does it launch `setup_win98.py --user --iso … --target
<FOLDER>/C --work … --key-stdin --preview …` (key over stdin only,
never argv/log), show the progress page (status line, spinner,
live QEMU screen preview every 0.5 s, optional log), and on success
save `settings.ini` (`machine = …`), optionally claim file types,
and `execv()` itself so the normal machine boots. Cancel/close
during install terminates setup; status 3 (key rejected) clears the
key field and refocuses it. **Quit/close on the form → `RunAssistant`
returns false → process exits 0, nothing written** (no settings file
is created until a machine is accepted).

Finder opens while the assistant shows are kept, not lost: an
`.iso/.zip/.7z` fills the ISO field; anything else is queued
(“`X` will open when Windows 98 is ready.”) and started after setup
via `NEO98_HOST_OPEN_AFTER_SETUP` on the re-exec. A folder dropped
on the window goes straight to the existing-install flow.

Headless/test drive exists: `SDL_VIDEODRIVER=dummy` +
`NEO98_HOST_WIZARD="iso=…;key=…;folder=…;install|existing=…;quit"`
steps the same code without a person, printing `NEO98 WIZARD …`
lines (key never printed) — `host_setup.h:18-24`,
`tools/test_setup_assistant_host.py`. This is a test switch, not a
user-facing demo mode.

### 2.2 “Use existing installation…” — the no-CD path

`existing:` (lines 543-563) + `WindowsIn()`/`HoldsWindows()`
(lines 186-220): the chosen folder, or the **only** subfolder of it
that qualifies, must contain all of

```
WINDOWS\EXPLORER.EXE   WINDOWS\SYSTEM.DAT
WINDOWS\USER.DAT       WINDOWS\FONTS\VGAFIX.FON
```

(the same `REQUIRED` set as `tools/win98_import.py`). A folder that
is already a Neo98 drive (`Ready`, has `.neo98-setup.json`) is used
where it lies. Otherwise Neo98 **copies** it (APFS clone, seconds)
to `<machine>/C` — never inside the source, never over an existing
`C`/`C.registry`; falls back to a free `~/Neo98` / `~/Windows 98` /
`~/Windows 98 N` — after an “Import this Windows 98 installation?”
confirmation, by running `win98_import.py SOURCE --target <machine>/C`
with the bundled Python. Original stays untouched; no CD, no key.
The import adds the `.neo98-index` sidecar the host volume opens
drives by (without it: “Could not open drive C:” —
`docs/FIRST-START.md:179-195`) and strips macOS “locked” flags.
Choosing such a folder as the machine folder in Settings takes the
same path after a restart. On this machine no folder qualifies (§1).

### 2.3 Dev/checkout entry points — no UI at all without C:

- `python3 neo98.py run|host|cli [--exe …|--app …]`:
  `neo98.py:563-564` calls `win98_c.require()` **before** building/
  starting the host (for every HOST_COMMAND except `build`/
  `build-cli`). Without `build/win98-c/.neo98-setup.json`
  (`NEO98_WIN98_ROOT` may name another), it exits in the terminal:
  `No Windows 98 installation at {folder}. Run setup first:
  python3 neo98.py setup --iso '…'` (`tools/win98_c.py:46-47,77-82`).
  `tools/host_run.py:115` repeats `win98_c.require()`. No window.
- `python3 neo98.py build` is the one dev command that does **not**
  require C: (builds `neo98-host` only) — a build smoke test, not a
  runnable demo.
- Bare dev binary `neo98-host EXE FONT …` (what every test and
  `host_run.py` execs): if neither `--ram-drive` nor `--drive-c` nor
  a ready default C: exists, `SystemTreeHost::ExplainSetup()` prints
  “No configured Win98 folder at …. Run setup first: …” and exits 11
  (`neo98_host.cpp:1876-1879`, `tools/system_tree_host.h:35-40`).

## 3. Generated assets (`build/generated/*`): build-time dev input, not shipped

### 3.1 What the dev build needs and where it comes from

`neo98.py` (`generated_assets()`, lines 32-54) loads
`build/generated/<provenance>.json`; if missing/stale (generator
script or local input hash changed, `tools/provenance.py` SOURCES
table) it regenerates, then verifies every listed header's SHA-256
(a mismatch with unchanged generators = hand edit = hard error).
The assets and their Win98 sources:

| Provenance | Generator (`tools/…`) | Reads from the Win98 folder |
|---|---|---|
| `provenance.json` | `import_win98.py` | USER32 oracle + system font (whole folder via `win98_c`) |
| `registry-provenance.json` | `import_registry.py` (+ network/display/hardware setup) | `SYSTEM.DAT`/`USER.DAT` hives → native registry image `win98_registry_data.h`; inputs `WINDOWS/INF/NETAMD.INF`, `NETTRANS.INF` |
| `message-table-provenance.json` | `message_table_assets.py` | KERNEL32 message table → `win98_message_table.h` |
| `text-provenance.json` | `import_text.py`, `import_dibeng.py` | `DIBENG.DLL` + `SSERIFE.FON` → `text_fonts.h`/`text_vectors.h` |
| `dibeng-provenance.json` | `import_dibeng.py` | `SYSTEM/DIBENG.DLL` → `dibeng_vectors.h` |
| `marlett-provenance.json` | `marlett_glyphs.py` | `FONTS/MARLETT.TTF` → `marlett_glyphs.h` |
| `user-resources-provenance.json` | `import_user_resources.py` | `SYSTEM/USER.EXE` → `user_resources.h` (+ `gdi_data_fixtures`) |
| `user-` / `frame-control-` / `dialog-provenance.json` | `test_user_draw.py`/`import_user.py`/`gui_inventory.py`, `test_frame_control.py`, `import_dialog.py` | `USER.EXE` oracle runs → `user_vectors.h`, `frame_control_vectors.h`, `dialog_reference.h` |
| `font-charset[-info]-provenance.json` | `extract_font_charset*.py` | `GDI.EXE`/`GDI32.DLL` → `font_charset_tables.h`, `font_charset_info.h` |
| `winmine-provenance.json` | `import_winmine.py` | separately imported Win95 `WINMINE.EXE` (not from setup) |

`neo98.py:72-257` (`win98_assets`, `registry_assets`,
`message_table_assets`, `text_assets`, `user_assets`,
`marlett_assets`, `user_resource_assets`, …) each refuse to run
without a ready folder: `RuntimeError(win98_c.NOT_READY…)` /
`win98_c.require()`. In the **public** release several generators
simply do not exist (`tools/import_win98.py`, `tools/unicorn_assets.py`
absent from `/tmp/neo98`); `generated_assets()` then raises
“This operation needs internal comparison tools unavailable in the
public release: …” (neo98.py:41-44). Those headers are
`#include "../build/generated/…"`d by `src/*.cpp` (e.g.
`dib_text.cpp:6,9`, `x86_format.cpp:7`, `registry.cpp:8`,
`user_draw.cpp:6`, `x86_atoms.cpp:5`, `x86_gdi.cpp:17`, …) for the
comparison/test runners built by `native_app.build_test/build_fast`
(non-content path, `native_app.py:412-425,588-595,722-729`).

### 3.2 The release host/app: pre-generated by _exclusion_

The shipped host is built the other way (`native_app.build_host`,
`hives_only = source == 'neo98_host.cpp'`, lines 743-763):

- Compiled with `-DNEO98_RUNTIME_CONTENT`: every
  `#include "../build/generated/…"` above is guarded out
  (`#ifndef NEO98_RUNTIME_CONTENT`, e.g. `dibeng.cpp:5`,
  `win98_rect.cpp:118`, `x86_format.cpp:4-8`) and replaced by tables
  loaded **at startup from the mounted C:** DLLs (USER.EXE/USER32,
  GDI.EXE/GDI32, KERNEL32/KRNL386, COMCTL32, COMDLG32, MMSYSTEM,
  SERIALUI, LOCALE.NLS/MSVCRT, NLS/codepages, fonts) by
  `HostWindowsData::Load` (`tools/host_windows_data.h`;
  `neo98_host.cpp:1900-1905`).
- `src/registry.cpp` is compiled separately with
  `-DNEO98_NO_REGISTRY_IMAGE`; the registry comes from the hives:
  `HostRegistry::Start` reads `C:\WINDOWS\SYSTEM.DAT` +
  `USER.DAT` (+ `INF\NETAMD.INF`/`NETCLI.INF`) through the guest
  file system, journal on top (`tools/host_registry.h:43-77`).
- The system font comes from `C:\WINDOWS\FONTS\VGAFIX.FON`'s first
  RT_FONT resource (`HostSystemFont::Load`, `host_registry.h:167-218`);
  the app passes that guest path as FONT, dev runs pass the extracted
  `build/generated/notepad-fixedsys.fnt` if present
  (`host_run.py:160`).
- `release_dependencies()` (native_app.py:537-567, called for every
  runtime-content link) **fails the build** if any object depends on
  a FORBIDDEN header — the 31 Windows-derived names in
  `tools/check_release_embedded.py:16-25` (`dibeng_vectors.h`,
  `text_vectors.h`, `user_vectors.h`, `win98_message_table.h`,
  `nls_tables.h`, `user_resources.h`, `atom_upper.h`,
  `font_charset_*.h`, `marlett_glyphs.h`, `win98_registry_data.h`,
  `notepad-fixedsys.fnt`, `gdi_palette_tables.h`, …).
- One generated header _is_ still produced at build time for the
  release: `build/generated/arm64_api_table.inc`, from
  `tools/arm64_sdk.py` reading `sdk/api/*.api` (`arm64_table()`,
  native_app.py:229-232) — Neo98's own SDK tables, no Win98 content.
- `setup_win98.generate_assets()` with `user=True` (the app path)
  likewise skips all dev assets: “Public hosts read resources from
  the installed tree at runtime” (setup_win98.py:710-719); it only
  syncs programs and clears caches.

The bundle inventory confirms it (`tools/mac_app.py:8-31`:
“(no file of Win98: registry and system font come from the machine
folder at start)”; agent 01 §2): `MacOS/Neo98`, `neo98-dock-helper`,
Frameworks (SDL2-compat, SDL3, Unicorn2, DOSBox-Pure), `Neo98.layout`
(saved-state field table of the host binary itself, not Win98 data),
`setup/tools/*.py`, `toolkit/` (QEMU/mtools/cabextract/tesseract/
python3.12 for setup), host-device stubs (`NEO98HW.EXE`,
`NEO98CAP.DRV`, `NEO98FF.DLL`, `CAMERA.EXE/.LNK`). No
`build/generated/`, no `.fnt`, no registry image, nothing to
“re-import” at runtime.

### 3.3 What happens when the assets/C: are missing at runtime

| Situation | Observed behaviour |
|---|---|
| Release app, no ready machine | Assistant (§2.1). Nothing else is attempted. |
| Release host, marker present but C: DLLs missing/damaged | `Neo98: Missing Windows file <X>. Run the setup assistant.` or `Unsupported or damaged Windows 98 SE data in <X>. Run the setup assistant.` → exit 11 (`host_windows_data.h:285-289`, `neo98_host.cpp:1902-1904`). Missing font file: `Missing Windows font …` likewise (line 499). |
| Hives missing/undecodable | `NEO98 HOST registry starts from nothing/image/hives … error=N` logged; `HostRegistry::Start` returns false and the guest boots with an empty registry (shell effectively dead). |
| `VGAFIX.FON` missing | `NEO98 HOST system font C:\WINDOWS\FONTS\VGAFIX.FON not found`, then `return 3` before SDL starts (`neo98_host.cpp:2062-2066,2155`). |
| Folder without `.neo98-index` sidecar (raw copy, pre-import) | Drive open fails: “Could not open drive C:” (`docs/FIRST-START.md:179-183`) — this is why the existing-install path imports first. |
| Dev binary, no ready C: | `No configured Win98 folder at …. Run setup first:` → exit 11 (§2.3). |
| Source-checkout test runner build, no `build/generated` | `clang: error: '../build/generated/<x>.h' file not found`; `test_public.py` classifies it `NEEDS-WIN98` (“Runtime objects need generated Windows data”) instead of failing (§5). |

## 4. Running a single Win32 program without a full install? No

Docs advertise, and the code implements, direct launch — but always
_on top of_ a ready C::

- `python3 neo98.py run --exe 'C:\WINDOWS\NOTEPAD.EXE'`,
  `run --app mspaint|notepad|calc|…` (`docs/BUILDING.md:44-57`,
  `tools/app_programs.py` APPLICATIONS: every profile's `source` is
  a path inside the Win98 folder; `--exe` “by guest path out of the
  Win98 folder **or by host path**”, neo98.py:476-478).
  `host_run.py` still does `win98_c.require()` first (line 115),
  mounts that folder as C: (or `--system-tree` under an alternate
  `--drive-c`/`--ram-drive`), and passes
  `C:\WINDOWS\FONTS\VGAFIX.FON` as FONT fallback.
- A host-path `--exe` is seeded into the guest volume as
  `C:\WINDOWS\<name>` (`.EXE`) or `C:\WINDOWS\SYSTEM\<name>`
  (DLL) by the file-argument loop in `neo98_host.cpp:2043-2051` —
  but before any guest code runs, the host has already mounted C:,
  loaded the DLL tables (`HostWindowsData`), started the registry
  from the hives and WININIT. Without those files it exits 11/3
  (§3.3). A lone third-party `.exe` therefore still needs, in
  practice, the KERNEL32/USER32/GDI32 (+ whichever original-route
  DLLs it imports: SHELL32, COMDLG32, MSVCRT, … — `dll_routes.h`),
  `SYSTEM.DAT`/`USER.DAT` and `VGAFIX.FON` on C:. There is no
  supported “bring only your exe” mode in the app or CLI.
- Finder/`open program.exe` before a machine exists: queued by the
  assistant, started only after setup completes (§2.1). Game
  machines likewise require a ready main machine as their source
  (`neo98_host.cpp:1739-1742`: “main machine … is missing” → 15).
- SDK ARM64 samples (`sdk/samples/hello.c`, `window.c`,
  `mines.cpp`, `player/player.c`; `docs/ARM64-APPS.md`): these are
  the closest thing to a self-contained demo — musl statically
  linked, no MSVCRT/SHELL32 needed, built with
  `python3 neo98.py sdk-build hello.c -o hello.exe`. But the docs'
  own run instruction is “copy it to drive C: and open it …, or
  `neo98.py run --exe 'C:\hello.exe'`” — i.e. inside a machine,
  with the same startup table/hive/font loads. (And on Intel under
  tl they'd need the Hypervisor path, stubbed today — agent 01 §9.5.)
- The only genuine lone-exe machinery is internal: test runners
  (`probe_application.cpp`, `tools/*_fixture.c` compiled to guest
  PE/DOS fixtures) run with `--exe C:\FIXTURE.EXE --system-tree
  <dir> --drive-c <dir> --no-registry-file`, where `<dir>` is a
  private clone of the pristine Win98 snapshot
  (`tools/test_public.py`/`win98_c.use_pristine`, `docs/BUILDING.md:88-99`).
  Not a user feature, and not CDN-free.

## 5. Demo / self-test / bundled sample? None for users; tests exist for developers

- **No `--demo`, `--self-test` or sample-program mode** in the app:
  `Neo98 --help` (neo98_host.cpp:1695-1704) lists only
  `--machine/--exe/--command/--scale/--desktop/--fullscreen/
  --offline/--net-listen/--drive/--cdrom/--registry/--clock/
  --host-clock` and game-machine verbs. On Apple Silicon `--help`
  prints that and exits 0 before any machine check — the only
  zero-asset user-visible behaviour (but see §7: under tl it never
  prints). The bundled `Resources/*.EXE` are Win98-side host-device
  drivers (hardware manager, camera, force-feedback), seeded into
  C: at runtime — not demos.
- **Developer test suite** (`tools/`, 395 `test_*.cpp`, 702
  `test_*.py`, ~732 `*fixture*` files): `python3 tools/test_public.py`
  is the CDN-free CI suite — “Drive C: is deliberately missing: a
  test that needs Windows stops with the setup hint, and is counted
  as NEEDS-WIN98, not as a failure” (test_public.py:9-11,54-59).
  It first tries `native_app.object_directory()`; without
  `build/generated` headers that build is short-circuited to
  `WINDOWS_DATA` and every test that compiles `src/` itself is
  reported NEEDS-WIN98 without compiling (lines 108-116,200-207).
  Truly CDN-free tests are the native unit tests that include only
  `src/*.h` (e.g. `tools/test_address_space.cpp` →
  `src/x86_address_space.h`, no generated header, no drive) and
  pure-Python tool tests; `_guest`/`_native` tests that include
  `build/generated/*.h` (`test_gdi.cpp:6` → `text_vectors.h`) or
  call `runner_windows`/`use_pristine` need a Win98 drive or the
  private generators. `neo98.py test-gdi` (neo98.py:140-163) builds
  four such runners — all include generated headers, so not
  CDN-free in a public checkout either.
- **Headless assistant driving** (`NEO98_HOST_WIZARD`, above) and
  `tools/test_setup_assistant_host.py` exercise the assistant UI
  logic without a person — on a Mac that can run the host. They
  still need QEMU/tools + an ISO (or a fake ready folder) to go
  past the form.

So: on an Apple Silicon Mac with a toolchain, CDN-free exercisable
surface = assistant window, `--help`, headless wizard steps, and
the test_public subset that doesn't compile `src/`. On this Intel
host under tl, §7 applies to all of it.

## 6. What the user must supply

Either path, exactly one of:

**A. Fresh install (assistant → Install, or `neo98.py setup --iso`)**
- Windows 98 **Second Edition, Full** (not upgrade), English or
  German, bootable, as `.iso` or an `.iso` inside `.zip`/`.7z`
  (~626–656 MB; pinned hashes/profile `win98se-en-4.10.2222` /
  `win98se-de-4.10.2222` in `tools/win98_isos.json` — other layouts
  must match the validated content profile: full product types
  1/9, critical-file SHA-256 pins; upgrade/FE/other languages
  rejected by `check_iso`).
- The 25-character product key that came with it (typed, sent over
  stdin to setup, never logged; validated locally as 25 alphanumerics
  and by Windows Setup itself).
- ~2 GB free disk (README:44). Setup then runs QEMU `qemu-system-i386`
  from the bundled toolkit (~20 min, several guest restarts), copies
  the installed disk into `<machine>/C` with its done-marker, and
  the first EXPLORER start runs RunOnce/Active Setup (~10–40 s).

**B. Existing installation (assistant → Use existing installation…,
or Settings machine folder)**
- A folder (itself, or containing exactly one qualifying subfolder)
  holding `WINDOWS\EXPLORER.EXE`, `WINDOWS\SYSTEM.DAT`,
  `WINDOWS\USER.DAT`, `WINDOWS\FONTS\VGAFIX.FON` — i.e. a whole
  copied drive C: from a real Win98 PC (95 OSR2 drives also work for
  tests, per BUILDING.md:101-110, but the assistant's import is
  documented for 98). No CD, no key. Neo98 clones it; the original
  is never modified.

Nothing else is supplied by the user: the host, toolkit (QEMU,
mtools, cabextract, tesseract, Python), DOSBox-Pure core, fonts/
registry tables are all either in the bundle or read out of the
installed C: at runtime (§3.2).

## 7. Exact first-run experience under tl (Intel, this machine)

Method: extracted release app at `/tmp/neo98-run/Neo98.app`
(v0.2.36, arm64), scratch HOMEs in `/tmp/neo98-a10/home-{help,run}`,
`TL_TRACE_IMPORTS=1`, 25–30 s subprocess timeouts; logs
`/tmp/neo98-a10/{help,noargs}.log`. Corroborates agent 01 run2
(`/tmp/neo98-a01/runlog/run2.err`, `01-release-dmg.md` §8) almost
line for line.

1. `tl-run …/MacOS/Neo98 --help` → **no stdout at all**, rc = −6
   (SIGABRT). `tl-run …/MacOS/Neo98` (no args) → no stdout, still
   blocked at the 25 s timeout (killed). In both cases the scratch
   HOME afterwards is **empty** — no `settings.ini`, no logs dir:
   execution never reaches `HostSettings::Load`, let alone
   `RunAssistant`.
2. tl's own trace shows the loader succeeding completely: thin
   arm64 `LC_MAIN`, segments mapped, chained binds applied to main
   + `libunicorn.2.dylib` + `libSDL2-2.0.0.dylib` (+ stray arm64
   `libz`), 114 initializers enumerated and run (agent 01 §8).
3. The first guest SDL call (from guest initializers, before
   `main()`'s `--help`/assistant branches can print — the help
   string exists in the release binary but is never reached)
   enters sdl2-compat's dynapi init, which tries its SDL3
   candidates — `@loader_path/libSDL3.dylib`, framework paths,
   `$HOME/Library/Frameworks/SDL3.framework/…` built via
   `getuid/getpwuid/snprintf` — 8 `dlopen` calls in total, **all
   routed to the host dlopen and all failing**
   (`incompatible architecture (have 'arm64', need 'x86_64h')`,
   verified by agent 01). tl intercepts `dlsym` but not `dlopen`,
   and only pre-loads `LC_LOAD_*` images.
4. sdl2-compat then shows its failure dialog through _host_ AppKit:
   `NSApplication sharedApplication → setActivationPolicy: →
   finishLaunching → activateIgnoringOtherApps: → NSAlert
   (setAlertStyle:/setMessageText:/setInformativeText:) → runModal`.
   (Strings in `libSDL2-2.0.0.dylib`: “Failed loading SDL3
   library.”, “SDL Dynamic API Failure!”.) In the `--help` run
   `runModal` returned and the guest called `abort()`; in the
   no-args run `runModal` blocked past the timeout. Either way:
   **no Neo98/SDL window, no setup assistant, no “Set up Neo98”
   form, no error text from Neo98 itself** — only tl-run's
   diagnostics on stderr.
5. Even past that wall, the assistant would be next to unreachable:
   `NEO98Assistant` is a guest-defined AppKit subclass (messages to
   guest-defined classes return nil in tl today — agent 01 §9.2),
   Install would need to `execve` the arm64 toolkit helpers
   (QEMU/python/mtools → host “bad CPU type”, §9.6), and any guest
   Win98 code would need FEX's arm64 JIT interpreted instruction-
   by-instruction (§9.3) plus a real C: (§6). `tl info` on every
   Mach-O in the bundle _does_ succeed (exit 0, agent 01 §8a) —
   that, plus the loader/bind/init progress above, is the entire
   CDN-free surface under tl today.

Native Apple-Silicon first run for contrast (README:48-64 +
§2.1): Gatekeeper “app from the internet” prompt → assistant form
as described → Install → QEMU Win98 Setup progress with live
preview (~20 min) → teal Win98 desktop (first-logon RunOnce pass)
→ Explorer/taskbar; subsequent launches go straight to the desktop
(`Ready` → boot), and `.exe` double-clicks open in the machine.

## 8. Bottom line

- Minimal Win98-free state on the intended platform: **the empty
  setup assistant** (and `--help`). It needs tools to _install_,
  an ISO+key or a copied C: to _finish_, and nothing at all to _show_.
- Minimal state under tl on Intel: **`tl info` parses; `tl run`
  reaches guest initializers and dies in sdl2-compat's SDL3
  `dlopen`** — before `--help`, before settings are read, before
  the assistant's AppKit code runs. Supplying a Win98 ISO/C: would
  not change this (the wall is in the host's SDL loading, weeks
  before C: is read); fixing it needs tl guest-`dlopen` (agent 01
  §9.1), then guest-ObjC classes (§9.2), then exec interception
  for the toolkit (§9.6) — and only then does the ISO/key question
  in §6 become the binding constraint.
- Generated assets need no user action in any supported path:
  test runners regenerate them from an installed C: (or skip
  `NEEDS-WIN98`); the release host never reads them.
