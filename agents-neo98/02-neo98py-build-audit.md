# Agent 02 — `neo98.py` macOS `app`/`build`/`run` build audit (Intel → arm64 cross-build)

Scope: `/tmp/neo98/neo98.py` and every tool it invokes for the macOS `app`, `build`, `run` commands only.
Host audited: Intel x86_64, macOS 15.8.5 (SDK 15.5, CLT only, no Xcode), Homebrew prefix `/usr/local`.
All build probes were run in the scratch copy `/tmp/neo98-a02/neo98`; `/tmp/neo98` was not modified.

## TL;DR

- `python3 neo98.py build` / `run` die immediately on this host at the arch gate
  (`tools/host_build_options.py:29-32`): darwin + x86_64 → `local = None` → "The host requires macOS ARM64 or Linux x86_64".
  **Verified** in scratch: `NEO98: The host requires macOS ARM64 or Linux x86_64`.
- `python3 neo98.py app` on darwin **bypasses that gate entirely** (`neo98.py:523-526` only calls
  `configure()` for `HOST_COMMANDS` or the *Linux* app). It fails later, in the compile plumbing,
  because every compile/link/CMake step assumes "darwin ⇒ the compiler defaults to arm64".
- The macOS host build needs **no Win98 folder and no generated `build/generated/*.h` assets**
  (runtime-content mode, see §4). Generated assets + `win98_c.require()` only gate `run` (not `build`/`app`).
- Minimal cross-build = **4 small patches** (`native_app.py`, `build_dosbox_pure.py`, `build_fex_host.py`,
  `build_unicorn_host.py`) + **env/PATH setup** (Intel `brew install llvm lld`, hand-built arm64 SDL2,
  `NEO98_DWARFDUMP`). `tools/mac_app.py` needs **no patch at all**. Each dependency was cross-built
  successfully in scratch (FEX, Unicorn, DOSBox Pure, SDL2 — evidence in §7).
- Codesigning is ad-hoc only (`NEO98_SIGN_IDENTITY` default `-`); `app`/`build`/`run` never notarize.
  Notarization lives only in `tools/make_release_assets.py --notarize` (not invoked by these commands).

---

## 1. Command dispatch map

| Command | Entry | Gate | What actually builds |
|---|---|---|---|
| `python3 neo98.py build` | `neo98.py:560-567` → `host_command(build_only=True)` (`neo98.py:345-354`) → `tools/host_run.py --build-only` | `configure()` at `neo98.py:524` **and again** at `host_run.py:105` — fatal on Intel | `native_app.build_host()` (`host_run.py:108-110`) |
| `python3 neo98.py run` / `host` | `neo98.py:560-567` → `host_run.py` (full run) | same `configure()` gate, plus `win98_c.require()` (`neo98.py:563-564`, `host_run.py:115`) | `build_host()` then exec of the arm64 binary — impossible on Intel anyway |
| `python3 neo98.py app` (darwin) | `neo98.py:552-559` → `analysis_python()` + `tools/mac_app.py app [--no-build]` | **no `configure()` gate on darwin** (`neo98.py:523`) | `mac_app.build_app()` (`mac_app.py:441`) → `native_app.build_host()` unless `--no-build` |
| `python3 neo98.py dmg` | same dispatch, `mac_app.py dmg` | no gate | `build_app()` + `tools/dmg_layout.py` (dmgbuild, `mac_app.py:544-545`) |

`cli`/`build-cli` are Linux-x64-only (`neo98.py:401-404`, `host_build_options.py:33-35`) — out of scope.

### `analysis_python()` — runs for every command above
`neo98.py:57-69`: creates `build/analysis-venv` and pip-installs `tools/requirements.txt`
(`pefile==2024.8.26, unicorn==2.1.4, capstone==5.0.9, Pillow==12.3.0, dmgbuild==1.6.7` on darwin).
These are **host** tools (x86_64 wheels are correct here). **Verified on this host** with brew
Python 3.15: venv created and all wheels installed; then `app --no-build` correctly failed only with
"`build/native-app/neo98-host` is missing; run python3 neo98.py build first" (`mac_app.py:446`).

## 2. Prerequisite checks (arch / SDK / Homebrew)

1. **Arch gate** — `tools/host_build_options.py:23-32` (`resolve()`):
   `local` is `macos-arm64` only if `sys.platform=='darwin' and machine in ('arm64','aarch64')`;
   darwin/x86_64 → `None` → `RuntimeError('The host requires macOS ARM64 or Linux x86_64')` (line 30);
   explicit `--target macos-arm64` on Intel → "cross compilation is unavailable" (line 32;
   help text line 14 says the same). Blocks `build`/`run`/`host`, **not** `app` on darwin.
2. **Compiler/toolchain gate** — `neo98.py:319-339` (`tool_environment()`):
   PATH candidates in order: `$NEO98_LLVM_BIN`, `build/toolchain/usr/lib/llvm-18/bin`,
   `/opt/homebrew/opt/llvm/bin`, `/opt/homebrew/opt/lld/bin`, `/usr/local/opt/llvm/bin`, `/usr/local/opt/lld/bin`.
   Then a hard `shutil.which` check for `git, make, clang, clang++, ld.lld, llvm-ar, llvm-objcopy,
   llvm-objdump, llvm-cxxfilt` (lines 335-338) — error text says `brew install llvm lld`.
   On this host neither llvm nor lld is installed → **this is the first failure inside `build_host()`**
   (verified via `build_fex_host.py` probe). Intel Homebrew installs to `/usr/local/opt/{llvm,lld}` —
   both paths are already in the candidate list (line 330), so no patch is needed here.
   Note the check list omits `llvm-rc`, `lld-link`, `llvm-dlltool`, which `build_host_devices.py`
   needs later (`tools/build_host_devices.py:99-113,240-246,264`); they are found via the same PATH
   candidates after `brew install llvm lld`.
3. **SDK** — no explicit SDK check anywhere in the path. `SDKROOT`/`DEVELOPER_DIR` are tracked in the
   object-cache identity (`tools/native_build.py:112-123`), not validated. The CLT SDK (15.5) is
   sufficient: verified `Hypervisor.tbd` exports `arm64-macos` targets and a trivial
   `-arch arm64 … -framework Hypervisor -framework Metal -framework AppKit` link + ad-hoc
   `codesign` + `strip` all work from this Intel host.

## 3. Dependency fetching / compilation (all triggered from `native_app.build_host()`)

`build_host()` (`tools/native_app.py:655-799`) is the single macOS compile driver. In order:

1. `build_host_devices.build()` (line 672 → `tools/build_host_devices.py:269-290`): builds the
   i686 PE files `NEO98HW.EXE/NEO98CAP.DRV/NEO98FF.DLL/CAMERA.EXE` with
   `clang --target=i686-pc-windows-msvc` + `lld-link /machine:x86` + `llvm-rc`/`llvm-dlltool`.
   **Host-arch independent** (explicit PE targets); only needs brew llvm/lld tools on PATH. No patch.
2. `unicorn_dependencies.ensure('unicorn')` (lines 730-734 → `tools/unicorn_dependencies.py:44-91`):
   downloads pinned Unicorn 2.1.4 tarball (`unicorn/dependencies.json`, sha256-checked) into
   `third_party/unicorn`. Also used for `dosbox-pure` (`build_dosbox_pure.py:2251-2252`) and `stb`
   (media only, off by default). Network required on first build; no arch logic.
3. Runtime objects (`compile_objects`, lines 754-763): `src/fiber_aarch64.S` +
   `src/<~190>.cpp` with `[*FAST_FLAGS, *STATE_FLAGS]` into `build/native-app/object-cache-fast`.
   - `fiber_source()` (`native_app.py:76-81`) keys off `native_x64()` = *Linux* x86_64 only, so on
     darwin x86_64 it correctly picks `fiber_aarch64.S` — but nothing passes `-arch arm64`, so the
     assembler defaults to x86_64 and fails (`error: brackets expression not supported on this target`,
     verified). **The `-arch` flag is missing everywhere** (`FLAGS` line 25, `FAST_FLAGS` line 455).
   - `STATE_FLAGS` (line 472) passes `-mllvm -opt-disable=globalopt -mllvm -opt-bisect-verbose=0`.
     **Apple clang rejects these** (`Unknown command line argument '-opt-disable=globalopt'`, verified);
     upstream Homebrew clang accepts them. ⇒ The compiler must be **Homebrew clang**, not `/usr/bin/clang++`
     — which is exactly what `tool_environment()` PATH ordering achieves once `brew install llvm` exists.
   - Object-cache identity includes flags + build env (`native_build.py:169-173`), so adding `-arch arm64`
     to the flag lists invalidates stale caches automatically. No stamp surgery needed.
4. **SDL2** (lines 764-765): `sdl2-config --cflags/--libs` looked up on the **process** PATH (not
   `tool_environment()`'s). On Intel, `brew install sdl2` would give x86_64 `sdl2-compat` — wrong arch.
   ⇒ Hand-build arm64 SDL2 (see §6); `tools/build_sdl2.py` is **Linux-only** (its `REQUIRED` feature
   check at lines 74-83 demands X11/Wayland/etc. and fails on macOS) and is not used by the mac path.
5. **Unicorn C++ lib** — `unicorn_library()` (lines 61-73) → `tools/build_unicorn_host.py:811-847`:
   clones `third_party/unicorn` to `build/unicorn-host/source`, applies in-script patches
   (`PATCHES`, lines 732-757), then:
   `cmake -S … -B … -G Ninja -DCMAKE_BUILD_TYPE=Release -DUNICORN_ARCH=x86 -DBUILD_SHARED_LIBS=ON …`
   (`CMAKE_ARGUMENTS`, lines 37-40; **no `-arch` / `CMAKE_OSX_ARCHITECTURES`**), `cmake --build`,
   copies `libunicorn.2.dylib`, `install_name_tool -id @rpath/…`, ad-hoc `codesign` (lines 838-843).
   Stamp identity includes `CMAKE_ARGUMENTS` (line 785) → patching it auto-invalidates.
   **Trap found by probe:** Unicorn's `CMakeLists.txt:201` probes `${CMAKE_C_COMPILER} -dM -E -`
   *without* `-arch`; on Intel it sees `__x86_64__`, picks the i386 host TCG backend and adds
   `-m64 -mcx16` (lines 208-215) → `clang: error: unsupported option '-mcx16'`. `-DCMAKE_OSX_ARCHITECTURES=arm64`
   and `-DCMAKE_SYSTEM_PROCESSOR=arm64` alone do **not** fix the probe. The working lever is passing
   **wrapper compilers** as `-DCMAKE_C_COMPILER`/`-DCMAKE_CXX_COMPILER` (probe then sees `__aarch64__`).
   (Unicorn also force-sets the compiler to `/usr/bin/cc` when `CMAKE_C_COMPILER` is unset,
   `CMakeLists.txt:29-31`, which is why the `CC` env var alone is unreliable here.)
6. **DOSBox Pure** — `dos_vm_objects()` (lines 88-102) → `tools/build_dosbox_pure.py:2249-2312`:
   compiles the pinned tree with a hand-rolled file list (no CMake), `CXX = '/usr/bin/clang++'`
   hard-coded (line 78, deliberate: LTO bitcode must match the system linker, comment lines 72-77),
   `FLAGS` (lines 79-83) has **no `-arch`**; the arm64 JIT path is `#if defined(__APPLE__) && defined(__aarch64__)`
   (line 838) so it silently compiles the wrong dynrec config for x86_64. Dylib link at lines 2298-2301
   also lacks `-arch`. Stamp identity includes `FLAGS` JSON (line 2204) → patching auto-invalidates.
7. **FEXCore** — `fex_objects()` (lines 296-312, skipped only if `NEO98_WITH_FEX=0`) →
   `tools/build_fex_host.py:135-157`: downloads pins from `fex/dependencies.json`, applies
   `fex/patches/*.patch`, then `cmake -G Ninja … -DTUNE_CPU=apple-m1 -DENABLE_LTO=OFF
   -DCMAKE_CXX_FLAGS=-idirafter … -include …/fex_darwin_prelude.h` (`cmake_arguments()`, lines 46-57;
   **no arch flags**) with `CC=clang CXX=clang++` from `tool_environment()` (lines 137-139), builds only
   the 8 static libs (`LIBRARIES`, lines 39-42). The host-side compile of `tools/host_fex_cpu.cpp` uses
   `compile_flags()` (lines 66-68: `-DARCHITECTURE_arm64=1` already hard-coded, but no `-arch`).
   **Traps found by probe:** (a) FEX `CMakeLists.txt:93` hard-fails on x86_64 *hosts* keyed off
   `CMAKE_SYSTEM_PROCESSOR` — `-DCMAKE_OSX_ARCHITECTURES=arm64` does not fool it; pass
   `-DCMAKE_SYSTEM_PROCESSOR=arm64`. (b) This host has brew `fmt` installed, so FEX's
   `find_package(fmt QUIET)` (`FEXCore/CMakeLists.txt:433-439`) finds the x86_64 system fmt and the
   bundled `External/fmt/libfmt.a` target never exists → add `-DCMAKE_DISABLE_FIND_PACKAGE_fmt=ON`.
8. **Metal / menu / arm64-machine objects** (lines 767-776): `host_metal_objects` (252-263),
   `host_menu_objects` (273-293, AppKit/QuartzCore/CoreWLAN/IOKit/AVFoundation… frameworks),
   `arm64_objects` (215-226: `tools/host_arm64_cpu.cpp` + `-framework Hypervisor`, plus
   `arm64_dx.system_modules()`). All take the caller's `flags` → covered by the `FAST_FLAGS` patch.
   - `arm64_objects` also triggers the **ARM64 guest SDK generation**: `arm64_dx.system_modules()`
     (`tools/arm64_dx.py:164-196`) → `arm64_sdk.generate()` (`tools/arm64_sdk.py:728-781`) compiles
     aarch64 PE libs with `clang --target=aarch64-pc-windows-msvc` + `lld-link /machine:arm64`
     (host-arch independent) and downloads `musl-math`/`pl_mpeg` pins (`sdk_dependencies.ensure`,
     `arm64_sdk.py:791,843`). `tool()` (`arm64_sdk.py:670-675`) searches PATH, then **only**
     `/opt/homebrew/...` paths — no `/usr/local` fallback. On Intel it works iff PATH already contains
     `/usr/local/opt/llvm/bin:/usr/local/opt/lld/bin` (the env from `tool_environment()` is *not*
     passed to these bare `subprocess.run` calls). If `lld-link` is missing, `system_modules()`
     degrades gracefully to an empty module table (`arm64_dx.py:182-188`) — non-fatal.
9. **Link + sign** — `cached_runner` (`native_app.py:125-185`): `clang++ <flags> … -o <tmp>`, then
   `sign_for_hypervisor()` (lines 203-212) ad-hoc codesigns with
   `tools/arm64_hypervisor.entitlements` (allow-jit, allow-unsigned-executable-memory, hypervisor,
   camera, audio-input). **`codesign` on Intel signs arm64 binaries fine** (verified). Cache keys
   include flags/env/file hashes (lines 147-150).
10. **State layout** (lines 786-795): `tools/state_layout.py` + `tools/state_frames.py` parse the
    arm64 DWARF/`llvm-objdump` output — both run fine on Intel *if* the LLVM tools are found.
    `state_layout.py:36` hard-codes `DWARFDUMP = '/opt/homebrew/opt/llvm/bin/llvm-dwarfdump'`
    (Applebrew path!) with a `NEO98_DWARFDUMP` override; `state_frames.py:295-296` derives its tool
    dir from it. Failure is **non-fatal**: warning + no `.layout` sidecar (`native_app.py:524-534`),
    and the app still bundles (with a warning, `mac_app.py:466-471`).
11. **Dock helper** (lines 797-798, 912-925): `build_dock_helper` has its own hard-coded
    `clang++ -std=c++17 -O2 -fobjc-arc … -framework AppKit` line (line 922) — not covered by
    `FAST_FLAGS`; patch it too.

`NEO98_WITH_HOST_MEDIA=1` (default off, `native_app.py:266-270`) would additionally build the Kodi
host-media stack — keep it off for the minimal build.

## 4. Generated assets & the Win98 folder — what the macOS host actually needs

**The macOS interactive host (`neo98_host.cpp`) needs neither.** `build_host()` sets
`hives_only = runtime_content = True` for it (lines 743-748), compiles `src/registry.cpp` with
`-DNEO98_NO_REGISTRY_IMAGE` (lines 761-763), and **skips the whole asset block** at lines 721-729
(the `if source != "neo98_host.cpp"` guard). Consequences:

- Every `#include "../build/generated/…"` in `src/` is guarded by `#ifndef NEO98_RUNTIME_CONTENT`
  (spot-checked: `src/win98_rect.cpp:118`, `src/dib_text.cpp:3-9`, `src/x86_format.cpp:5-9`,
  `src/user_draw.cpp:222-226`, `src/x86_font_create.cpp:8-10`, `src/win98_gdi_object_type.h:3-7`).
  `release_dependencies()` (lines 537-567) actively rejects any generated-Win98 header leaking into
  release objects. Verified: `win98_rect.cpp` compiles cross with `-DNEO98_RUNTIME_CONTENT`
  (and fails without it, as expected).
- The only two generated files the host build produces are in-process and Win98-free:
  `build/generated/arm64_api_table.inc` (`arm64_table()` line 749 → `arm64_sdk.generate_table()`,
  pure Python over `sdk/api`) and `build/generated/arm64_system_modules.inc` (`arm64_dx.system_modules()`).
- `export_contract_assets()` (lines 28-32) only checks that checked-in `src/interface_*.h` exist.

By contrast, the **test/probe runners** (`build_test` lines 421-425, non-content `build_fast`
lines 588-595) call `win98_assets()`, `text_assets()`, `user_assets()`, `frame_control_assets()`,
`dialog_assets()`, `registry_assets()`, `message_table_assets()`, `comparison_assets()` — which need
internal-only scripts absent from this public clone (`tools/import_win98.py`, `tools/gui_inventory.py`,
`tools/test_user_draw.py`, …; table in `tools/provenance.py:32-70`; `neo98.py:40-44` raises
"internal comparison tools unavailable in the public release") and a finished Win98 folder
(`tools/win98_c.py:40` `NEO98_WIN98_ROOT` or `build/win98-c`, marker `.neo98-setup.json`,
`ready()`/`require()` lines 68-82). **None of that is on the `app`/`build` macOS path.**

`run` (as opposed to `build`) does require the folder: `neo98.py:563-564` and `host_run.py:115-171`
(resolve exe/font out of `build/win98-c`). But `run` on the Intel host is moot — the product is an
arm64 binary for the tl loader. `setup` (creating the folder) is out of scope for this audit.

## 5. Bundle assembly (`tools/mac_app.py`, `app` command) — no patch needed

`build_app()` (lines 441-531) is entirely arch-neutral host tooling:

- Copies `build/native-app/neo98-host` → `Contents/MacOS/Neo98`, `neo98-dock-helper`, and every
  non-system library `otool -L` names (SDL2, Unicorn, DOSBox dylib passed explicitly at line 458)
  into `Contents/Frameworks`, rewrites install names to `@rpath/...` via `install_name_tool`
  (`fix_install_names`, lines 274-289), `strip -S -x` (line 461). `otool`/`install_name_tool`/`strip`
  from the Intel CLT handle arm64 Mach-O correctly (verified).
- `sdl3_library()` (lines 225-234): only engages if libSDL2 is Homebrew's sdl2-compat shim
  (byte-search for `@loader_path/libSDL3.dylib`). With a hand-built real SDL2 it returns `None`.
  Its fallback search paths already include `/usr/local/opt/sdl3/lib` (line 230) — Intel-safe anyway.
- Copies setup-assistant Python files (lines 481-484), host-device PE files (lines 499-503),
  `COPYING`/`LICENSES`, icon via `sips`/`iconutil` (lines 167-183, arch-neutral), `Info.plist`
  (`LSMinimumSystemVersion 13.0`, line 359 — see the minos note in §6).
- **Setup toolkit is optional**: if `build/setup-toolkit/manifest.json` exists it is copied
  (lines 487-489), else a warning is printed and the bundle still completes (lines 490-491).
  Building the toolkit (`tools/setup_toolkit.py`) is *not* invoked by `app`, and cross-building it
  would need its own fixes (`python_pin()` line 120 returns `python-macos-arm64` on any darwin host;
  QEMU/mtools/cabextract builds lack `-arch`; tesseract is copied from the host). Skip it:
  the consequence is only that in-app ISO setup on the target Mac falls back to Homebrew tools.
- Signing: `signing_identity()` = `$NEO98_SIGN_IDENTITY` or `-` (lines 401-407). Frameworks and the
  dock helper are codesigned ad-hoc (lines 480, 508), QEMU in a toolkit with
  `tools/qemu.entitlements` + allow-jit check (lines 410-421), then the bundle is sealed with
  `arm64_hypervisor.entitlements` and `codesign --verify --deep --strict` (lines 424-438).
  **No notarization anywhere in `mac_app.py`** (docstring line 32: "nothing is notarised");
  `xcrun notarytool` exists only in `tools/make_release_assets.py:137-145` behind `--notarize`.
- `write_release(resources, 'macos-arm64')` (line 497) hard-codes the correct platform string for
  our bundle (only writes `release.json` if `NEO98_RELEASE_VERSION` is set, lines 324-338).
- Final leftover-library check (lines 521-527) guarantees no `/usr/local` (or `/opt/homebrew`)
  references survive into the bundle — exactly what we need.

`dmg` additionally runs `tools/dmg_layout.py` (dmgbuild from the venv, no Finder/AppleScript);
host-arch fine, but not needed for the tl goal.

## 6. Minimal change set

### Must patch (in your writable copy of the tree — stamps auto-invalidate, see §3)

| # | File | Change |
|---|---|---|
| 1 | `tools/native_app.py:25` (`FLAGS`) and `:455` (`FAST_FLAGS`) | Append `['-arch', 'arm64', '-mmacosx-version-min=13.0']`. Covers runtime/host/metal/menu/arm64/DOS-provider objects and the final link (`cached_runner` passes the same flags to `clang++`, line 168). The `-mmacosx-version-min=13.0` matters: without it Apple/Homebrew clang stamps `minos 15.0` (verified) while `Info.plist` promises 13.0 (`mac_app.py:359`). |
| 2 | `tools/native_app.py:922` (`build_dock_helper`) | Add `'-arch', 'arm64', '-mmacosx-version-min=13.0'` to its hard-coded `clang++` line. |
| 3 | `tools/build_dosbox_pure.py:79-83` (`FLAGS`) + `:2300` (dylib link) | Add `'-arch', 'arm64', '-mmacosx-version-min=13.0'`. (`CXX='/usr/bin/clang++'` stays — LTO bitcode must match system ld, lines 72-77.) |
| 4 | `tools/build_fex_host.py:46-57` (`cmake_arguments()`) | Add `-DCMAKE_OSX_ARCHITECTURES=arm64 -DCMAKE_OSX_DEPLOYMENT_TARGET=13.0 -DCMAKE_SYSTEM_NAME=Darwin -DCMAKE_SYSTEM_PROCESSOR=arm64 -DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY -DCMAKE_DISABLE_FIND_PACKAGE_fmt=ON`. (`SYSTEM_PROCESSOR` defeats FEX's x86_64-host guard; `STATIC_LIBRARY` avoids executing arm64 try-compile binaries on Intel; `DISABLE_FIND_PACKAGE_fmt` defeats this host's brew fmt — harmless elsewhere.) |
| 4b | `tools/build_fex_host.py:66-68` (`compile_flags()`) | Prepend `['-arch', 'arm64', '-mmacosx-version-min=13.0']` (for `tools/host_fex_cpu.cpp`). |
| 5 | `tools/build_unicorn_host.py:37-40` (`CMAKE_ARGUMENTS`) | Add `-DCMAKE_OSX_ARCHITECTURES=arm64 -DCMAKE_OSX_DEPLOYMENT_TARGET=13.0 -DCMAKE_SYSTEM_NAME=Darwin -DCMAKE_SYSTEM_PROCESSOR=arm64 -DCMAKE_C_COMPILER=<wrapper> -DCMAKE_CXX_COMPILER=<wrapper++>` where the wrappers exec the real clang with `-arch arm64 -mmacosx-version-min=13.0` (e.g. `/path/to/toolchain/clang-arm64`). The wrapper compilers are the load-bearing part: Unicorn probes compiler macros without `-arch` (`CMakeLists.txt:201`) and misdetect​s the host as i386 otherwise. |

### Drive manually / env only (no patch)

- **SDL2 (arm64)**: build the pinned SDL 2.30.12 (`tools/build_sdl2.py:27-31` pin) by hand:
  `cmake -DCMAKE_OSX_ARCHITECTURES=arm64 -DCMAKE_OSX_DEPLOYMENT_TARGET=13.0 -DCMAKE_INSTALL_PREFIX=<prefix> -DSDL_SHARED=ON -DSDL_STATIC=OFF -DSDL_TEST=OFF` + `ninja install/strip`, then put `<prefix>/bin` first on PATH so `sdl2-config` (`native_app.py:764-765`) reports arm64. Do **not** use `tools/build_sdl2.py` on macOS (Linux-only feature check) and do not `brew install sdl2` (x86_64).
- **Intel Homebrew LLVM/LLD**: `brew install llvm lld cmake ninja pkg-config` (keg-only; not currently installed on this host). Their `/usr/local/opt/{llvm,lld}/bin` are already `tool_environment()` candidates (`neo98.py:329-330`); additionally export them on the process PATH for the bare subprocesses that don't use that env (`sdl2-config`, `arm64_sdk.py:670-675,768`, state-layout tools). Homebrew clang is **required** for the `-mllvm` STATE_FLAGS (§3.3); Apple clang also works for everything *except* those flags.
- **`NEO98_DWARFDUMP=/usr/local/opt/llvm/bin/llvm-dwarfdump`** — optional; otherwise the saved-state `.layout` sidecar is silently dropped (warning only).
- **`NEO98_LLVM_BIN`** — optional if using the standard brew paths above.
- **`tools/mac_app.py`** — no patch. **`tools/host_build_options.py`** — no patch if you use the `app` command (darwin `app` never calls `configure()`); patch `resolve()` lines 23-32 only if you insist on the `build`/`run` commands (and bypass `win98_c.require()` for `run`, which is pointless on Intel anyway).
- **`tools/arm64_sdk.py:670-675`** (`tool()` lacks `/usr/local` fallbacks) — PATH export suffices; patching to add `/usr/local/opt/{llvm,lld}/bin` is a nice-to-have.
- Keep `NEO98_WITH_HOST_MEDIA` unset/off and `NEO98_WITH_FEX` unset (FEX on; `NEO98_WITH_FEX=0` is a valid Unicorn-only fallback, `native_app.py:305,339-341`).

### Ordered cross-build recipe

```sh
# 0. Prerequisites on the Intel host (one-time)
brew install llvm lld cmake ninja pkg-config        # Intel bottles → /usr/local/opt/{llvm,lld}
xcode-select --install                               # CLT already present here (SDK 15.5)

# 1. Writable copy (never build in the read-only /tmp/neo98 clone)
cp -Rc /tmp/neo98 /tmp/neo98-a02/neo98 && cd /tmp/neo98-a02/neo98

# 2. Compiler wrappers for Unicorn's macro probe
mkdir -p /tmp/neo98-a02/toolchain
printf '#!/bin/sh\nexec /usr/bin/clang -arch arm64 -mmacosx-version-min=13.0 "$@"\n'   > /tmp/neo98-a02/toolchain/clang-arm64
printf '#!/bin/sh\nexec /usr/bin/clang++ -arch arm64 -mmacosx-version-min=13.0 "$@"\n' > /tmp/neo98-a02/toolchain/clang++-arm64
chmod +x /tmp/neo98-a02/toolchain/clang-arm64 /tmp/neo98-a02/toolchain/clang++-arm64

# 3. Apply the 5 patches from the table above to the copy
#    (native_app.py FLAGS/FAST_FLAGS + dock helper; build_dosbox_pure.py FLAGS+link;
#     build_fex_host.py cmake_arguments + compile_flags;
#     build_unicorn_host.py CMAKE_ARGUMENTS incl. -DCMAKE_C_COMPILER=/tmp/neo98-a02/toolchain/clang-arm64
#                                          -DCMAKE_CXX_COMPILER=/tmp/neo98-a02/toolchain/clang++-arm64)

# 4. arm64 SDL2 from the pinned tarball (sha256 ac356ea5…48ea, tools/build_sdl2.py:30)
curl -sLO https://github.com/libsdl-org/SDL/releases/download/release-2.30.12/SDL2-2.30.12.tar.gz
tar xzf SDL2-2.30.12.tar.gz
cmake -S SDL2-2.30.12 -B sdl-build -G Ninja -DCMAKE_BUILD_TYPE=Release \
      -DCMAKE_OSX_ARCHITECTURES=arm64 -DCMAKE_OSX_DEPLOYMENT_TARGET=13.0 \
      -DCMAKE_INSTALL_PREFIX=/tmp/neo98-a02/sdl-prefix -DCMAKE_INSTALL_LIBDIR=lib \
      -DSDL_SHARED=ON -DSDL_STATIC=OFF -DSDL_TEST=OFF
ninja -C sdl-build install/strip

# 5. Environment: brew LLVM/LLD + arm64 sdl2-config first on PATH
export PATH=/tmp/neo98-a02/sdl-prefix/bin:/usr/local/opt/llvm/bin:/usr/local/opt/lld/bin:$PATH
export NEO98_DWARFDUMP=/usr/local/opt/llvm/bin/llvm-dwarfdump   # optional but recommended

# 6. Build the app (first run downloads sha256-pinned FEX/Unicorn/DOSBox/musl/pl_mpeg;
#    no Win98 folder needed; darwin `app` skips the host_build_options arch gate)
python3 neo98.py app
#    → build/Neo98.app   (setup toolkit absent → warning only, bundle still complete)

# 7. Verify
file build/Neo98.app/Contents/MacOS/Neo98            # Mach-O 64-bit executable arm64
otool -L build/Neo98.app/Contents/MacOS/Neo98        # only @rpath/... + system libs
codesign --verify --deep --strict build/Neo98.app    # ad-hoc signature, hermetic bundle
```

## 7. Verification evidence (scratch probes, this host)

All of the following were executed in `/tmp/neo98-a02` (copy of the tree; patches applied only there):

- `python3 neo98.py build` → `NEO98: The host requires macOS ARM64 or Linux x86_64` (gate, §2.1).
- `python3 neo98.py app --no-build` → analysis venv created, pinned wheels install cleanly under
  Python 3.15, then the expected "neo98-host is missing" error (`mac_app.py:446`) — proving the
  darwin `app` path has no arch gate and the venv step works on Intel.
- Trivial `-arch arm64 … -framework Hypervisor/Metal/AppKit` link: **OK**; default `minos 15.0`
  vs `13.0` with `-mmacosx-version-min=13.0` (motivates the flag); ad-hoc `codesign` with
  `arm64_hypervisor.entitlements` and `strip -S -x` on the arm64 output: **OK**.
- `src/fiber_aarch64.S` assembled with `-arch arm64`: **OK** (`Mach-O 64-bit object arm64`);
  without `-arch`: fails on x86_64 target (motivates patch #1).
- `src/win98_rect.cpp` with `-DNEO98_RUNTIME_CONTENT -arch arm64`: **OK**; Apple clang +
  `-mllvm -opt-disable=globalopt`: **rejected** (motivates Homebrew clang, §3.3).
- **Unicorn**: plain `-DCMAKE_OSX_ARCHITECTURES=arm64` (±`SYSTEM_PROCESSOR`) configure → build fails
  (`-mcx16` for x86_64 target, §3.5); with wrapper compilers → `libunicorn.2.dylib: Mach-O 64-bit
  dynamically linked shared library arm64` **built OK**.
- **FEX**: stock args → `build_fex_host.py` first hits the `tool_environment()` missing-`ld.lld`
  gate (with a shim `NEO98_LLVM_BIN` for the probe), then FEX's own x86_64-host `FATAL_ERROR`
  (§3.7a), then the missing bundled-fmt target (§3.7b). With patch #4 → all 8 libs built;
  extracted objects are `Mach-O 64-bit object arm64`.
- **DOSBox Pure**: with patch #3 → `libdosbox-pure.dylib: Mach-O 64-bit dynamically linked shared library arm64`.
- **SDL2 2.30.12**: manual cmake with `OSX_ARCHITECTURES=arm64` → `libSDL2…dylib: … arm64`,
  and its `sdl2-config --cflags --libs` points at the arm64 prefix.

Not yet run end-to-end: the full `native_app.build_host()` link in the patched copy (needs the
`brew install llvm lld` step + SDL prefix on PATH). Every constituent cross-build above succeeded;
remaining risk is concentrated in integration details (state-layout tool discovery — non-fatal —
and `codesign --verify --deep --strict` inside `mac_app.seal()`, which is arch-independent).

## 8. Hard-coded arm64-host / Homebrew assumptions inventory

| Location | Assumption | Breaks? | Fix |
|---|---|---|---|
| `tools/host_build_options.py:24-32` | darwin ⇒ arm64 (`platform.machine()` must be arm64) | Fatal for `build`/`run`; bypassed by darwin `app` (`neo98.py:523`) | Use `app`, or patch `resolve()` |
| `native_app.py:25,455,472` + `:922` | compiler defaults to host arch = arm64; no `-arch` anywhere | Fatal (fiber asm, STATE_FLAGS on Apple clang) | Patch #1/#2; Homebrew clang via PATH |
| `native_app.py:764-765` | `sdl2-config` on PATH matches target arch | Fatal/wrong-arch link with Intel brew sdl2 | Hand-built arm64 SDL2 first on PATH |
| `build_unicorn_host.py:37-40` + Unicorn `CMakeLists.txt:201,29-31` | compiler probe sees host macros | Fatal (`-mcx16`, i386 backend) | Patch #5 (wrapper compilers) |
| `build_fex_host.py:46-57` + FEX `CMakeLists.txt:93` | `CMAKE_SYSTEM_PROCESSOR` = arm64 | Fatal x86_64-host rejection | Patch #4 |
| `build_dosbox_pure.py:78-83` | `/usr/bin/clang++` defaults to arm64 | Silent wrong-arch dynrec (`__aarch64__` guard, line 838) | Patch #3 |
| `arm64_sdk.py:670-675` `tool()` | Homebrew = `/opt/homebrew` only | `lld-link` not found on Intel | PATH export (or patch) |
| `state_layout.py:36` | `llvm-dwarfdump` at `/opt/homebrew/opt/llvm/bin/…` | `.layout` sidecar dropped (warning only) | `NEO98_DWARFDUMP` env |
| `neo98.py:329-330` `tool_environment()` | lists both brew prefixes | No — `/usr/local/opt/{llvm,lld}` already included | — |
| `mac_app.py:230` SDL3 search | includes `/usr/local/opt/sdl3/lib` | No — Intel-safe; unused with real SDL2 | — |
| `mac_app.py:497` | platform string `'macos-arm64'` | Correct for our bundle | — |
| `mac_app.py:359` | `LSMinimumSystemVersion 13.0` | Mismatch unless `-mmacosx-version-min=13.0` (default stamps 15.0 here) | Included in patches #1-5 |
| `setup_toolkit.py:120,123-139` | darwin ⇒ arm64 python/q make | Only if building the optional toolkit | Skip toolkit (warning-only in `mac_app.py:490-491`) |
| `.github/workflows/{ci,release}.yml:35,77` | `test "$(uname -m)" = arm64` | CI-only guard, documents intended host | — (not patched) |

### Bottom line for the tl goal

`python3 neo98.py app` in a patched writable copy, with Intel `brew install llvm lld`, a hand-built
arm64 SDL2, and the PATH/env setup above, produces an arm64 `build/Neo98.app` whose `Contents/MacOS/Neo98`
(+ bundled `@rpath` SDL2/Unicorn/DOSBox dylibs) is the artifact to feed to `tl`. No Win98 folder, no
`build/generated` assets, no notarization, and no `mac_app.py` changes are required. The `build`/`run`
commands remain gated by design (`host_build_options.py:29-32`) and `run` additionally needs the Win98
folder (`win98_c.require()`) — neither is needed to obtain the bundle.
