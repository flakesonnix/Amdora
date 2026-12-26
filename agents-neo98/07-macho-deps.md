# 07 — Neo98 macOS binary dependencies (static inventory)

Agent 07. Sources: Neo98 repo `horvath456/neo98` shallow-cloned to
`/tmp/neo98-a07/neo98` at commit `d8a5ab0e65d72147d1f48b9bd8da5254c0ae3d2b`
(all `tools/…`, `neo98.py`, `CMakeLists.txt` line cites below are that tree);
TL sources in `TranslationLayer/src/{loader,hostcall,main,memory,tlh}.c/h`
(line numbers re-verified at the end of inventory — the TL working tree was
being edited concurrently by other agents, notably the guest-`dlopen`
intercept landed mid-inventory, see §5.4). No DMG was used; agent 01
verifies these predictions against the shipped binary (§7 checklist).

Classes: **(a)** system → host x86_64 OK · **(b)** Homebrew → arm64 bottle
needed as guest dep · **(c)** bundled in `Neo98.app` → guest dep from bundle ·
**(d)** statically linked → no issue.

## 0. TL caps — current verified values

| Cap | Value | Where |
|---|---|---|
| `MAX_IMPORTS` | 200000 | `tl.h:67`; enforced `hostcall.c:73,80,114` |
| `MAX_GUEST_SYMS` | 200000 | `tl.h:68` (duplicated `hostcall.c:20`) |
| `MAX_REGIONS` | 65536 | `tl.h:45`; full-message `memory.c:67-71` |
| per-dep init array | 256 / dep image | `loader.c:382` (`LoaderSnap.inits[256]`), caps `loader.c:434,440,443` |
| global dep-init array | 512 | `tl.h:111`, `loader.c:18`; filled `loader.c:536` |
| main-image total inits | 512 (deps first!) | `main.c:155-167` |
| `g_libs` / `g_libhandles` | 32 | `tl.h:87-88`; silently dropped beyond 32 at `loader.c:82` |
| `g_rpaths` | 16 | `tl.h:110`, `loader.c:79` |
| segments / sections | 64 / 1024 | `loader.c:8,15` |
| dep images (startup) | 64 snaps, 128 loaded names | `loader.c:505-506` |
| runtime dlopen closure | 32 images, depth 6 | `loader.c:548,575-576` |
| TLS descriptors `g_tlv` | 8192 | `hostcall.c:29`; stops adding at `loader.c:349` |
| guest-sym hash | 262144 slots, probe ≤1024 | `hostcall.c:22-54` |

All values match the historically known ones; nothing has been raised.

## 1. How the macOS app target is built

Root `CMakeLists.txt:3-4` is Linux-only and says so: *"This build requires
Linux x86_64. The macOS build uses neo98.py."* The macOS flow is:

```
neo98.py app ──▶ tools/mac_app.py:build_app()          (mac_app.py:441)
             └─▶ tools/native_app.py:build_host()      (native_app.py:655)
                   → build/native-app/neo98-host        ("Contents/MacOS/Neo98")
```

`mac_app.py:11-18` (docstring) states the shipped layout contract:

> `Contents/Frameworks/` every library `otool -L` names outside the system
> (SDL2, the SDL3 it opens, Unicorn) and the DOS machine, install names set
> to `@rpath`, the program's only rpath `@executable_path/../Frameworks`

Build-time brew packages (`docs/BUILDING.md:12`, `.github/workflows/release.yml:50`):
`llvm lld cmake ninja pkg-config sdl2` (+ `glib pixman tesseract` for the
toolkit, `release.yml:48-50`). Toolchain resolution prepends Homebrew LLVM
(`neo98.py:329-330`, `/opt/homebrew/opt/llvm/bin`, `/usr/local/opt/llvm/bin`),
so the release binary is produced by Homebrew `clang++` driving Apple
`ld64` (no `-fuse-ld=lld`, no explicit `-target`/`-arch`/
`-mmacosx-version-min` anywhere in `native_app.py`/`native_build.py` —
host-arch arm64, SDK-default deployment target; only `Info.plist`
`LSMinimumSystemVersion 13.0` at `mac_app.py:359` says 13.0). Build flags
for the shipped host are `FAST_FLAGS = ['-std=c++17', '-O2', '-g',
'-Werror=implicit-fallthrough']` (`native_app.py:455`) via `build_host`
(non-sanitized path). `THIRD_PARTY.md:18` confirms the SDL stack:
*"SDL 3 with sdl2-compat on the Mac, SDL 2.30 in the Linux package"*.

## 2. Main binary `Contents/MacOS/Neo98` (= `neo98-host`) — dependency table

Link line assembled at `native_app.py:764-782`: objects + `library`
(Unicorn) as inputs; link flags
`[-Wl,-rpath,<unicorn build lib>] + ['-lz', *sdl2-config --libs,
*frameworks, *objects]`. Post-link, `mac_app.py:458-461` copies it into the
bundle, rewrites install names/rpaths, then `strip -S -x`.

### 2.1 Dynamic libraries in `LC_LOAD_DYLIB` (predicted `otool -L` output)

| # | Library (install name in shipped app) | Origin in scripts | Class | Bundled? | TL handling / risk |
|---|---|---|---|---|---|
| 1 | `/usr/lib/libSystem.B.dylib` | implicit clang++ | (a) | — | `is_system_libname` matches (`loader.c:452`); host libSystem via `dlopen` in `resolve_symbol` (`hostcall.c:84`). OK. |
| 2 | `/usr/lib/libc++.1.dylib` | implicit `clang++` C++ runtime | (a) | — | Matches `"/usr/lib/libc++"` substring (`loader.c:452`). Host libc++ symbols via RTLD_DEFAULT/libhandles (`hostcall.c:97-105`). Guest C++ code *calling into* host libc++ across the boundary is the usual TL model; exceptions crossing guest frames would fail, but Neo98 src uses `throw/catch` in only 2 lines (`grep -rn "throw \|catch (" src/*.cpp` = 2) — low exposure. |
| 3 | `/usr/lib/libz.1.dylib` | explicit `'-lz'` (`native_app.py:781`) | (a) | — | **Missed by TL whitelist**: `is_system_libname` (`loader.c:451-453`) only matches libSystem/libobjc/libc++/libgcc/`/System/Library/Frameworks/`. TL will queue libz as a *guest dep*, try the absolute host path first (`loader.c:478`); on this Intel host that file exists (dyld cache stub/fat) so `dep_phase1` either fails the arm64 probe silently (harmless, retry later via host) or interprets the arm64 slice of libz as guest — either way not fatal, but it pollutes `g_libs` count and wastes a dep slot. See §5.2. |
| 4 | `@rpath/libSDL2*.dylib` (Homebrew sdl2-compat; versioned basename e.g. `libSDL2-2.0.0.dylib` — test only asserts `startswith('libSDL2')`, `test_mac_app_host.py:248`) | `sdl2-config --libs` → `-lSDL2` (`native_app.py:764-765`); brew `sdl2` formula is sdl2-compat 2.32.70 (`LICENSES/sdl2-compat-2.32.70.txt`) with its dep SDL3 3.4.14 (`LICENSES/sdl3-3.4.14.txt`) | **(c)** (provenance (b)) | Yes — copied by `collect_libraries` (`mac_app.py:237-271`), `-id @rpath/<name>` (`mac_app.py:276`) | Guest dep from `Contents/Frameworks`. **Rpath expansion bug** `loader.c:486` (§5.1) breaks direct `@rpath` resolution; rescued by basename search (§5.1). Its own LCs are system-only (else audit `mac_app.py:521-527` would fail). |
| 5 | `@rpath/libunicorn.2.dylib` | Neo98's own pinned Unicorn build: `BUILD_SHARED_LIBS=ON` (`build_unicorn_host.py:37`), `LIBRARY_NAME='libunicorn.2.dylib'` (`:36`), `-id @rpath/libunicorn.2.dylib` (`:841`); linked as file input + `-Wl,-rpath,<build/unicorn-host/lib>` pre-bundle (`native_app.py:779-780`) | **(c)** (own build, not brew) | Yes — recursive copy (`mac_app.py:14-15` names Unicorn explicitly) | Guest dep from Frameworks. Same rpath bug as #4. Contains a JIT (QEMU TCG) — guest arm64 code *emitting* arm64 code at runtime; see §5.6. |
| 6 | `/System/Library/Frameworks/Metal.framework/…/Metal` | `-framework Metal` (`native_app.py:263`, `host_metal_objects`) | (a) | — | System-skip (`loader.c:452`). Host Metal on an Intel Mac may lack a device — renderer falls back at runtime (`--gpu` selection), not a loader failure. |
| 7 | `…/Foundation.framework/…/Foundation` | `-framework Foundation` (`native_app.py:263`) | (a) | — | OK via host dlopen of framework path in `g_libs` loop (`hostcall.c:102-103`). |
| 8 | `…/Hypervisor.framework/…/Hypervisor` | `-framework Hypervisor` (`native_app.py:226`, `arm64_objects`, darwin-only) | (a) | — | System-skip, but **host capability absent on Intel**: `hv_vm_create` needs Apple Silicon + `com.apple.security.hypervisor` in the *host* (tl) signature. Only affects running ARM64 guest PE programs (docs/ARM64-APPS.md); Win98 x86 path doesn't need it at startup. Feature loss, not load failure. |
| 9 | `…/AppKit.framework/…/AppKit` | `-framework AppKit` (`native_app.py:290`) | (a) | — | Host classes OK; **guest-defined AppKit delegate classes are the problem** (§5.5), not the framework dep itself. |
| 10 | `…/QuartzCore.framework/…/QuartzCore` | `native_app.py:290` | (a) | — | As #9. |
| 11 | `…/UniformTypeIdentifiers.framework/…/UniformTypeIdentifiers` | `native_app.py:290` | (a) | — | As #9. |
| 12 | `…/CoreWLAN.framework/…/CoreWLAN` | `native_app.py:290` (Wi-Fi names) | (a) | — | Host has framework; consent/entitlement context differs in tl process. Runtime feature only. |
| 13 | `…/CoreLocation.framework/…/CoreLocation` | `native_app.py:290` | (a) | — | As #12. |
| 14 | `…/IOKit.framework/…/IOKit` | `native_app.py:290` | (a) | — | Host IOKit exists on Intel. OK as (a). |
| 15 | `…/AVFoundation.framework/…/AVFoundation` | `native_app.py:290` (mic/camera) | (a) | — | Host capture in tl process lacks camera/mic entitlements (`arm64_hypervisor.entitlements` is Neo98's, not tl's). Feature degradation only. |
| 16 | `…/CoreMedia.framework/…/CoreMedia` | `native_app.py:290` | (a) | — | As #15. |
| 17 | `…/CoreVideo.framework/…/CoreVideo` | `native_app.py:290` | (a) | — | As #15. |
| 18 | `…/ImageIO.framework/…/ImageIO`, `…/ScreenCaptureKit.framework/…/ScreenCaptureKit` | only if `NEO98_WITH_HOST_MEDIA=1` (`native_app.py:291-292`, gate `native_app.py:266-270`) | (a) | — | **Excluded from release builds** ("Release builds leave Media Center out", `docs/BUILDING.md`). Present only in custom local builds. |

Probable implicit extra: `/usr/lib/libobjc.A.dylib` — not named by any
script, but ObjC++ objects (`-fobjc-arc`, `native_app.py:259,289`) and
Foundation/AppKit re-export pull it in; clang may or may not list it
directly in the main binary's LCs. Either way TL whitelists it
(`loader.c:452`) and `objc_rt_init` dlopens it by absolute path
(`hostcall.c:227`). Agent 01 to confirm presence.

Count check: rows 1–17 ≈ **15–17 `LC_LOAD_DYLIB`s** in the main binary —
fits `g_libs[32]` (`loader.c:82`), see §5.3 for the cumulative caveat.

### 2.2 Libraries TL only meets at runtime (not in main's LC list)

| Library | How it is loaded | Class | TL path |
|---|---|---|---|
| `@rpath/libSDL3.dylib` (file `libSDL3.dylib` in Frameworks) | sdl2-compat dlopens SDL3 at runtime, first as `@loader_path/libSDL3.dylib` (`mac_app.py:225-227`); bundling special-cases it (`mac_app.py:267-270`, search paths incl. `/opt/homebrew/opt/sdl3/lib` `:229-230`); test asserts presence iff sdl2-compat references it (`test_mac_app_host.py:247-250`) | **(c)** (provenance (b): Homebrew `sdl3`, dep of `sdl2`) | **Not** a startup guest dep (no LC). Requires TL's guest-`dlopen` intercept: `dl_resolve_guest_path` (`hostcall.c:509-535`) tries execdir-relative `@loader_path/` (`:523`, wrong dir — SDL2 lives in Frameworks, not MacOS) then falls back to `<execdir>/../Frameworks/<base>` (`:528`) — **found**. Then `guest_load_image_at_runtime` (`loader.c:571-593`) maps it + closure (32-image/depth-6 caps, `:548,575`), runs its inits (`loader.c:586-591`). SDL3's own LCs are all system frameworks (CoreAudio/AudioToolbox/AVFoundation/AppKit/CoreVideo/ForceFeedback/GameController/IOKit/Metal/QuartzCore/VideoToolbox… — exact list is whatever brew SDL3 links; audit `mac_app.py:521-527` guarantees nothing non-system/@rpath remains). |
| `libdosbox-pure.dylib` (`@rpath/libdosbox-pure.dylib` id, `build_dosbox_pure.py:57,2299`) | Copied into Frameworks as an *extra* (`mac_app.py:457-458`: "The DOS machine is opened with dlopen, so otool does not name it"); guest code copies it to `$TMPDIR/neo98-dos-core-<pid>-<slot>.dylib` and dlopens the copy (`tools/host_dos_vm.cpp:165-188`), locating the original via `_NSGetExecutablePath` + `../Frameworks/libdosbox-pure.dylib` (`:133-143`) | **(c)** (own pinned build, `-dynamiclib -Wl,-exported_symbols_list` + `-pthread -flto`, `build_dosbox_pure.py:2298-2301`; 16 libretro exports) | Guest-dlopen intercept loads the TMPDIR copy by absolute path (`hostcall.c:517` arm64 probe `:475-493`). `_NSGetExecutablePath` is intercepted to return the *guest* path (`hostcall.c:558-563`), so the Frameworks search works. Per-dep init cap 256 applies to DOSBox's C++ globals (§5.3). Failure here only disables DOS programs, not startup. |

### 2.3 Statically linked — class (d), no LC entry

| Component | Evidence |
|---|---|
| **FEXCore** (8 archives): `libFEXCore.a`, `libFEXCore_Base.a`, `libJemallocDummy.a`, `libfmt.a`, `libxxhash.a`, `libsoftfloat_3e.a`, `libcephes_128bit.a`, `libtiny-json.a` | `tools/build_fex_host.py:39-42` (`LIBRARIES` list), built CMake Release with `-DENABLE_LTO=OFF` (`:56`), linked into host via `fex_objects()` returning `[*objects, *libraries]` as plain inputs (`native_app.py:296-312`). Always on macOS unless `NEO98_WITH_FEX=0` (`native_app.py:305`). No FEX dylib is copied to Frameworks (test's expected set is exactly {SDL2, SDL3?, Unicorn, dosbox}, `test_mac_app_host.py:247-250`). |
| Neo98 runtime (243 `src/*.cpp` TUs, `native_app.py:21`) + host TUs (`neo98_host.cpp`, `host_metal.mm`, menu/setup/seamless/scroll/dock/pasteboard/game_menu/state_window `.mm`, `host_devices/macos.mm`, `host_microphone_mac.mm`, `host_dos_vm.cpp`, `host_fex_cpu.cpp`, `host_arm64_cpu.cpp`, `host_arm64_modules.cpp`, `fiber_aarch64.S`) | Compiled to `.o` via `compile_objects` and linked directly (`native_app.py:754-782`). |
| libc/libSystem *parts* (crt1, `__init` glue), compiler-rt | Normal clang++ link; no separate LC. (compiler-rt files listed in `sdk/compiler-rt-files.json` relate to the Windows-target SDK, not the macOS host.) |

**Not on macOS:** Vulkan/shaderc (`-lvulkan` only in `native_x64()` Linux
branch, `native_app.py:696-700`), GTK/Wayland (Linux-only) — the macOS
rasterizer is Metal (`host_metal.mm`). QEMU/Tesseract are *not* linked into
the main binary at all (§3).

### 2.4 Bundling mechanics that produce the shipped LCs

`collect_libraries` (`mac_app.py:237-271`): BFS from the executable over
`otool -L` deps (`dependencies()`, `:192-197`), skipping names under
`SYSTEM_PREFIXES = ('/usr/lib/', '/System/')` (`:62`), copying every other
resolved file into `Contents/Frameworks/` (`:245-252`), plus the SDL3
runtime special-case (`:267-270`) and the dosbox extra (`:458`).
`fix_install_names` (`mac_app.py:274-289`): each Frameworks lib gets
`-id @rpath/<name>`, all its LC_RPATHs deleted, one LC_RPATH `@loader_path`
added; every consumer's LC_LOAD_DYLIBs rewritten to `@rpath/<new>`;
program's rpaths deleted, single `@executable_path/../Frameworks` added.
Audit (`mac_app.py:521-527`, mirrored `test_mac_app_host.py:241-245`):
fails the build if any binary still names a library outside
system/`@rpath/`, and asserts `rpaths(program) == ['@executable_path/../Frameworks']`.
Signing afterwards (`mac_app.py:507-518`) is irrelevant to TL (TL never
evaluates guest signatures).

## 3. Other Mach-O binaries inside `Neo98.app`

These are not linked into the main binary but ship in the bundle; if TL
(or setup) ever runs them, their deps classify as follows.

| Binary | Built by | LC deps (class) | rpath in bundle |
|---|---|---|---|
| `Contents/MacOS/neo98-dock-helper` | `build_dock_helper`, `clang++ -std=c++17 -O2 -fobjc-arc host_dock_helper.mm -framework AppKit` (`native_app.py:912-925`); copied + stripped + signed at `mac_app.py:474-480`, **no** `collect_libraries`/`fix_install_names` run on it | AppKit/Foundation/libSystem/libc++ only — (a) | none rewritten (build-time default; whatever clang/ld64 emitted). The main host *spawns* it per guest program (`tools/host_dock.h`) — see exec risk §5.5. |
| `Contents/Resources/toolkit/bin/qemu-system-i386` | Pinned QEMU 11.1.3 (`tools/setup_toolkit.json`), `--target-list=i386-softmmu --without-default-features --enable-tcg --enable-pixman` (`setup_toolkit.py:123-139`); `-Wl,-headerpad_max_install_names` (`:106-107,137`) so install_name_tool has room | brew `libpixman-1` + glib closure (`libglib-2.0`, likely `libpcre2-8`, `libintl` — exact set = build machine's brew closure, `docs/BUILDING.md:237-239`, `THIRD_PARTY.md:55-56`) → **(c)** in `toolkit/Frameworks/`; libz/libSystem → (a) | `@executable_path/../Frameworks` (→ `toolkit/Frameworks`) via shared `fix_install_names` (`setup_toolkit.py:196-208`) |
| `…/toolkit/bin/mtools` (+ symlinks `mformat mcopy mdel mmd mdir`, `setup_toolkit.py:238-239`) | Pinned mtools 4.0.50 autotools (`:110-116,236`) | libz/libSystem — (a); no bundled libs expected | — (system-only: `macos_bundle` skips `fix_install_names` when no renames, `:204-206`) |
| `…/toolkit/bin/cabextract` | Pinned cabextract 1.11 (`:241`), libmspack built-in | libz/libSystem — (a)/(d) for mspack | — |
| `…/toolkit/bin/tesseract` | Copied from build machine's `which tesseract` (`setup_toolkit.py:244-248`) | brew closure: `libtesseract`, `libleptonica`, and leptonica's deps (archive/png/jpeg/webp/curl-class libs as present on builder) → **(c)** in `toolkit/Frameworks/`, transitively copied (`macos_bundle`/`collect_libraries` recursion, `:196-216` audit fails on leftovers) | `@executable_path/../Frameworks` |
| `…/toolkit/python/bin/python3.12` + `lib/python3.12/lib-dynload/*.so` | Pinned `python-macos-arm64` CPython 3.12.16 python-build-standalone (`setup_toolkit.json`, unpacked `:266-267`; `libpython*` stripped if unreferenced `:296-297`) | `libpython3.12.dylib` (in `python/lib/`) + system — (c) within toolkit tree; extension `.so`s are dlopen'd by the import system at runtime | Internal `@loader_path/../lib`-style rpaths from upstream standalone build (not set by Neo98 scripts) |

Toolkit is copied into the app only if `build/setup-toolkit/manifest.json`
exists (`mac_app.py:487-491`), and every toolkit Mach-O is re-signed
(`mac_app.py:510-517`, QEMU gets JIT entitlement `:513-514`). The toolkit
is launched by the setup assistant (`tools/setup_win98.py:325` qemu,
`:1024` tool list) running under toolkit Python — i.e. as **child
processes**, which is the TL problem in §5.5, not a link problem.

## 4. Binary's own sections TL must handle

Toolchain: Homebrew clang++ (C++17, `-O2 -g`) + Apple ld64, ObjC++ with
`-fobjc-arc` for the `.mm` host files. Expected section inventory (verify
with agent 01, §7):

- **Chained fixups**: `LC_DYLD_CHAINED_FIXUPS` is certain in practice —
  Neo98's own `state_layout.py:785-798` parses it and hard-fails unless
  segment pointer formats ∈ {{2}, {6}} (`DYLD_CHAINED_PTR_64` /
  `DYLD_CHAINED_PTR_ARM64_OFFSET`, the plain-arm64 formats Apple ld64
  emits). TL supports exactly these plus arm64e 1/9/12
  (`loader.c:204-222`) and imports formats 1/2/3 (`loader.c:181-185`;
  ld64 default is 1). Classic bind/rebase streams should be empty/absent
  when chained fixups are present; TL applies both if present
  (`loader.c:364-368`) — a double-bind would be benign-idempotent for
  pointer-sized slots but agent 01 should confirm sizes are 0.
- **`__TEXT`**: `__text`, `__stubs` (+`__stub_helper`), `__const`,
  `__cstring`, `__gcc_except_table`, `__eh_frame`, `__unwind_info`,
  `__os_log`-class sections as generated.
- **`__DATA_CONST`**: `__got`, C++ vtables/RTTI in `__const`, `__cfstring`,
  `__objc_methname`, `__objc_classlist`/`__objc_catlist`/`__objc_protolist`/
  `__objc_imageinfo` (from the 10 `.mm` host files), and initializers as
  **`__init_offsets`** (S_INIT_FUNC_OFFSETS, 4-byte) on modern ld64/arm64
  and/or **`__mod_init_func`** (S_MOD_INIT_FUNC_POINTERS, 8-byte) —
  TL handles both *by section type* for the main image
  (`main.c:161-167`) and for dep images (`loader.c:438-444`).
- **`__DATA`**: `__data`, `__bss`, `__common`, `__la_symbol_ptr` if emitted,
  and the TLS sections below.
- **`__LINKEDIT`**: `LC_SYMTAB` (post-`strip -S -x`, `mac_app.py:461` —
  locals gone, undefined retained), `LC_DYSYMTAB`, `LC_FUNCTION_STARTS`,
  `LC_DATA_IN_CODE`, `LC_CODE_SIGNATURE`, `LC_BUILD_VERSION` (**ignored by
  TL**: no case in `loader.c:60-92`, so a minos newer than the Intel host
  does not block TL — good), `LC_MAIN` (crt1 register entry; TL sets both
  the stack array and x0–x3, `main.c:135-152`).
- **TLS** (`__thread_vars`, `__thread_data`, `__thread_bss`,
  `__thread_init`): TL's `scan_tlv_image` (`loader.c:332-360`) builds a
  template from `__thread_data`+`__thread_bss`, copies `__thread_init`
  funcs, and registers one descriptor per 24-byte `__thread_vars` entry.
  Direct `thread_local` in Neo98's own main-linked TUs is small:
  `src/opengl_context.cpp:1243` (3 vectors in one decl),
  `tools/host_fex_cpu.cpp:87` (2 PODs), `:101` (1 POD),
  `tools/host_arm64_cpu.cpp:249` (`Processor`, dynamic init),
  `src/render_profile.h:57` (function-local POD, merged across TUs).
  ⇒ main image ≈ **7 descriptors, ≲5 dynamic `__thread_init` funcs** from
  Neo98 code. FEXCore's archives (external pinned source, not in repo)
  and the guest dep images (SDL3/SDL2-compat/Unicorn/DOSBox all contain
  TLS) add an unknown but certainly ≪8192-worth more. TL runs thread-init
  funcs via `run_guest_fn2` (`hostcall.c:452` area) and drains
  `__cxa_thread_atexit` dtors (`hostcall.c:615-621`). **LOW risk.**
- **`__mod_init_func` / `__init_offsets` count estimate**: no Neo98 script
  generates an initializer list — entries are compiler-generated
  `__cxx_global_var_init` pointers from C++ globals/function-local statics
  across the 243 runtime TUs (`native_app.py:21`) + 18 host TUs + the FEX
  archives (unknown TU count; FEXCore does have file-scope singletons).
  A heuristic scan finds global/static-local object candidates in ~67 of
  260 Neo98 TUs (many false positives). Realistic main-image count:
  **order 100–300 entries** (1–3 per TU with dynamic init). This matters
  because caps are *cumulative and silent* (§5.3). Agent 01: section
  size ÷ 4 (offsets) or ÷ 8 (pointers) gives the exact number.

## 5. TL-loader risks, ranked

### 5.1 HIGH — `@executable_path`/`@loader_path` expansion bug hits Neo98's only rpath

`find_guest_lib` (`loader.c:482-499`) expands tokens inside LC_RPATH
entries as:

```c
// loader.c:486-487
snprintf(tmp,sizeof(tmp),"%s%s%s",exec_dir,rp,p1+strlen("@executable_path"));
snprintf(tmp,sizeof(tmp),"%s%s%s",loader_dir,rp,p1+strlen("@loader_path"));
```

The middle `%s` is the *whole* rpath string `rp`, not the prefix before
the token. For Neo98's sole rpath `@executable_path/../Frameworks` this
produces `<exec_dir>@executable_path/../Frameworks/../Frameworks` —
never exists. Same for dep libs' `@loader_path` →
`<loader_dir>@loader_path`. Direct `@loader_path/<file>` /
`@executable_path/<file>` *install names* are handled correctly
(`loader.c:493-494`), but Neo98's libs are named `@rpath/<file>`, so TL
falls through to `../lib/<base>` guesses (`loader.c:490-491`, wrong for a
Frameworks layout) and finally the recursive basename search
(`loader.c:497`, depth 6 from `root = exec_dir/../../..`, `:502`).

For a `.app` that root is the `.app`'s parent (`/Applications`,
`~/Downloads`, DMG mount `/Volumes/…`), and Frameworks files sit at
depth ~4, so SDL2/Unicorn are *usually* found — slowly (full-tree DFS,
readdir order ⇒ a same-named dylib in a sibling app could win) and
fragile if the tree above the app is deep or unreadable. Also note
`find_guest_lib` uses the *global* `g_rpaths`, which after
`dep_phase1` snapshot-restore (`loader.c:423`) is the main image's list
even when resolving a transitive dep's `@rpath` — harmless for Neo98
(all bundled libs share one Frameworks dir) but wrong in general.
**Fix:** use `p1-rp` as the prefix length in both `snprintf`s.

### 5.2 MEDIUM — `is_system_libname` whitelist is incomplete

`loader.c:451-453` matches only `libSystem`, `libobjc`, `/System/Library/Frameworks/`,
`libc++`, `libgcc`. Neo98's `-lz` → `/usr/lib/libz.1.dylib` is system (a)
but not matched, so TL attempts a guest dep load of the host's libz
(fails harmlessly or interprets it — §2.1 row 3). Same fate for any other
`/usr/lib/lib*.dylib` a dep may pull (SDL3 links e.g. iconv-class libs on
some builds). Neo98's *own* bundling audit uses the broader
`('/usr/lib/', '/System/')` prefixes (`mac_app.py:62`). Align TL's
function to those prefixes. Runtime-dlopen path already does this
(`hostcall.c:472-474`, `dl_is_system_path`).

### 5.3 MEDIUM — init-count caps (silent truncation)

Per-dep cap 256 (`loader.c:382,434-443`) is comfortable for SDL2-compat /
SDL3 / Unicorn (C libraries, handful of initializers each; SDL3 has some
C++ subsystems but far below 256). DOSBox Pure, if guest-dlopened, is a
200+-TU C++ codebase with many registered globals — plausibly 50–300
initializers; **verify count before relying on DOS programs**.

The main-image cap is the real risk: `main.c:155-167` copies dep inits
into a shared `inits[512]` *first* (`:156`), then main `LC_ROUTINES_64`
and main `__init_offsets`/`__mod_init_func` while `ninits<512`. With an
estimated 100–300 Neo98/FEX initializers plus dep inits this probably
fits, but if FEXCore pushes the total past ~480, trailing C++ globals are
silently never initialized (loop just stops; no diagnostic). Recommend:
raise main cap (e.g. 8192, heap-allocated) and log truncation. Same for
`g_dep_inits[512]` (`loader.c:536`).

Other caps vs. Neo98 (all LOW): `MAX_IMPORTS`/`MAX_GUEST_SYMS` 200000 —
Neo98+deps unique imports/exports estimate: main ~3–8k imports (mostly
libc/libc++/objc), SDL2 ~1k, SDL3 ~2.5k exports, Unicorn ~0.3k, DOSBox
16 exports — cumulative well under 1% of cap; hash load trivial.
`MAX_REGIONS` 65536 — segments ≈5/image × ~6 images + per-thread 8 MiB
stacks (`main.c:123`, `hostcall.c:892`) + guest `mmap` regions
(`hostcall.c:674ff` adds on success, `mprotect` is registry-only `:696`)
+ FEX/Unicorn JIT arenas via guest mmap — still orders of magnitude
under. `g_libs[32]`: main ~15–17 LCs fits, but the array is global and
snapshot-truncated per image; if SDL3's ~15 framework LCs were ever
*appended* on top of the main image's list during a runtime load,
framework paths past slot 32 would never be host-dlopened by
`resolve_symbol` (`hostcall.c:102-103`) and classrefs would resolve to the
return-0 stub. Count with `otool -L` (agent 01) and consider raising to
128. `g_rpaths[16]`, segs 64, sections 1024: no risk (Neo98: 1 rpath,
~5 segs, ~40 sections).

### 5.4 Guest `dlopen` — exists now, with sharp edges

TL intercepts guest `dlopen/dlsym/dlclose/dlerror`
(`hostcall.c:467ff`, dispatch `:795-852`) and loads arm64 images at
runtime (`loader.c:571-593`, inits run via `run_guest_fn2` `:586-591`).
For Neo98 this covers both runtime libs (§2.2): SDL3 via the
`../Frameworks/<base>` fallback (`hostcall.c:528`) and DOSBox via its
TMPDIR absolute copy (`hostcall.c:517`). Sharp edges:

- `@loader_path/` resolution uses the *main executable's* dir
  (`hostcall.c:512-514,523`), not the calling image's dir — wrong for
  SDL2→SDL3, saved only by the Frameworks fallback at `:528`. A dlopen
  from a toolkit binary would misresolve similarly.
- Closure caps 32 images / depth 6 (`loader.c:548,575`): fine for
  SDL3 (closure 1) and DOSBox (1).
- Only the first image's symbols are captured for `dlsym`
  (`capture_first`, `loader.c:555-560`; `hostcall.c:781-789`) — correct
  for both Neo98 cases (dlopen'd image is the one queried).
- Handles are fake (`actual|1`, `hostcall.c:813`); guest code passing a
  handle to a *host* function expecting a real `void*` (other than
  TL-intercepted dlsym/dlclose/dlerror) would break — SDL3/DOSBox paths
  don't do that.
- `dlclose` just decrements a refcount and leaks the mapping
  (`hostcall.c:826-829`) — fine for SDL3 (never closed) and DOSBox
  (one core image per session; Neo98 copies per session to a *new*
  TMPDIR path with pid+slot, so repeat sessions reload — mapping leak
  per session, address space only).

### 5.5 HIGH (functional, not loader) — child processes and guest ObjC classes

- **No `execve`/`posix_spawn`/`system` interception exists in TL**
  (`grep` over `hostcall.c` finds none). Neo98 spawns: `neo98-dock-helper`
  (per guest program), and during Windows installation the toolkit
  binaries via `setup_win98.py` (`qemu-system-i386`, `mcopy`, …,
  `setup_win98.py:325,1024`) under toolkit Python. Under TL those execs
  hit the host kernel with arm64 paths → `ENOEXEC`. Consequences: Dock
  icons for guest programs and the whole ISO-setup flow cannot work;
  the main app may survive if those code paths fail soft (DOSBox load
  failure is soft; setup assistant presumably is not exercised until
  user opts in). A TL-side fix is out of loader scope (needs
  fork+re-exec of `tl` on the guest path) — flagging as the largest
  *functional* gap after §5.1.
- **Guest-defined Objective-C classes**: `host_menu.mm`, `host_setup.mm`,
  `host_seamless.mm`, `host_dock.mm`, `host_pasteboard.mm`,
  `host_game_menu.mm`, `host_state_window.mm`, `host_devices/macos.mm`,
  `host_microphone_mac.mm`, `host_metal.mm` define AppKit delegate/view
  classes whose IMPs are guest arm64 code. TL maps their sections but
  never registers their classlists with host libobjc (dyld does that for
  real images; TL has no equivalent scan), and host AppKit calling a
  guest IMP would branch natively into arm64 bytes. TL's documented
  position (README: "messages to guest-defined objects return nil")
  applies: menus/setup windows/dock integration/seamless windows are
  expected to be broken; the SDL window itself (SDL2/SDL3 guest code
  calling host AppKit classes via `objc_msgSend` marshaling,
  `hostcall.c:274ff`) is the viable display path. This is the biggest
  risk to *seeing* anything, independent of dependency loading.

### 5.6 MEDIUM — JIT-inside-the-interpreter (FEX + Unicorn)

Both CPU engines are guest arm64 code containing JITs: FEXCore emits
AArch64 translation blocks into mmap'd buffers; Unicorn (QEMU TCG) does
the same. TL intercepts guest `mmap` and registers regions
(`hostcall.c:674ff`), `mprotect` is a no-op success (`:696`) and
`pthread_jit_write_protect_np` returns 1 (`:704ff`), so the interpreter
can execute JIT-emitted code *if* every emitted instruction is in TL's
decoder and the buffer came from `mmap` (a `malloc`'d code buffer would
fail the `in_regions(cpu.pc)` check at `interp.c:75`). Correctness is
plausible; performance will be dire (double translation: x86→AArch64
JIT→interpreted). `NEO98_CPU=unicorn` vs default `fex`
(`native_app.py:330-341`) selects which guest JIT TL interprets, but
both engines are always *linked* (FEX always on macOS, Unicorn always
the linked library), so this is not a dependency-loading issue.

### 5.7 LOW — misc

- `LC_LOAD_WEAK_DYLIB`/`LC_REEXPORT_DYLIB` are collected like strong deps
  (`loader.c:80-83`); a weak `@rpath` lib in Frameworks would be
  guest-loaded even if absent-safe. Neo98's audit suggests none exist.
- Fat images: TL picks the arm64 slice (`loader.c:32-41`). brew SDL2/SDL3
  bottles are thin arm64 (`arm64_sequoia`-class) — fine.
- Codesign/entitlements of guest images are ignored by TL (by design);
  Neo98's Hypervisor entitlement therefore grants nothing under TL
  (§2.1 row 8).

## 6. Summary classification

| Dependency | Class | TL verdict |
|---|---|---|
| libSystem, libc++, libobjc (implicit) | (a) | OK (whitelisted) |
| libz (`-lz`) | (a) | OK-ish; whitelist miss (§5.2) |
| Metal, Foundation, AppKit, QuartzCore, UniformTypeIdentifiers, CoreWLAN, CoreLocation, IOKit, AVFoundation, CoreMedia, CoreVideo, Hypervisor (+ImageIO/ScreenCaptureKit in media builds) | (a) | Load OK; Hypervisor/Metal-device/camera semantics absent on Intel host |
| libSDL2 (sdl2-compat) | (c) | Guest dep from Frameworks; **rpath bug §5.1** (basename-search rescue) |
| libSDL3 | (c) | Runtime dlopen only; guest-dlopen intercept + Frameworks fallback finds it |
| libunicorn.2.dylib | (c) | Guest dep from Frameworks; **rpath bug §5.1** |
| libdosbox-pure.dylib | (c) | Runtime dlopen of TMPDIR copy; intercept handles; init-cap check needed |
| FEXCore ×8 archives | (d) | Static; JIT-semantics risk §5.6 |
| Neo98 runtime + host objects | (d) | Static; init-cap §5.3, ObjC §5.5 |
| Toolkit libs (pixman/glib/tesseract closure) | (c) | Only if toolkit binaries run under TL — blocked by exec gap §5.5 |
| dock-helper deps | (a) | Blocked by exec gap §5.5 |

No dependency requires class (b) (raw Homebrew bottle) for the shipped
app: everything non-system is either bundled (c) or static (d). Class (b)
would only arise if TL were pointed at the pre-bundle
`build/native-app/neo98-host`, whose LCs carry `/opt/homebrew/lib/…`
absolute install names and an absolute `-Wl,-rpath,<build>/unicorn-host/lib`
(`native_app.py:780`) — not the supported target.

## 7. Verification checklist for agent 01 (DMG binary)

1. `otool -L` on `Contents/MacOS/Neo98`: confirm §2.1 rows/count (≤32),
   exact SDL2 basename, libobjc presence, libz install name.
2. `otool -l`: exactly one LC_RPATH `@executable_path/../Frameworks`;
   Frameworks libs: `-id @rpath/…`, LC_RPATH `@loader_path`;
   `LC_DYLD_CHAINED_FIXUPS` present, pointer formats {2}/{6}, imports
   format 1; classic bind/rebase sizes (expect 0).
3. Section sizes: `__init_offsets`/`__mod_init_func` element count for
   main + each Frameworks lib (vs caps 512 total / 256 per dep);
   `__thread_vars` count per image (vs 8192 global).
4. `otool -L` on `libSDL3.dylib`, `libdosbox-pure.dylib`, `libunicorn.2.dylib`:
   confirm all-system LCs (predicts (a) for every transitive dep).
5. List `Contents/Frameworks/` and `Contents/Resources/toolkit/Frameworks/`:
   compare against §2.2/§3 predictions (SDL2, SDL3?, Unicorn, dosbox +
   toolkit closure).
