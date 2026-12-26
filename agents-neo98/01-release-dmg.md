# Neo98 macOS release artifact — agent 01 (release DMG inspection)

Host: Intel x86_64, macOS 15.8.5 (24H350). Inspector dir: `/tmp/neo98-a01` (own
download + read-only mounts; `/tmp/neo98` untouched). Amdora sources untouched.
Only this report file was written in the project. DMG mounts were detached
after inspection (`hdiutil detach` → `"disk6" ejected`, twice; other agents' /
pre-existing mounts such as `/Volumes/Neo98`, `/Volumes/UTM` were left alone).

## Verdict (up front)

**tl's loader (`src/loader.c`) can handle Neo98's main binary and its
`LC_LOAD_DYLIB` guest dependencies today — the loader is not the bottleneck.**
Empirically (bounded `tl run`, §8): `tl info` parses every Mach-O in the
bundle; `tl run` maps the main image, guest-loads `libunicorn.2.dylib` +
`libSDL2-2.0.0.dylib` (+ a stray arm64 `libz` found by recursive search),
applies all chained binds, runs all 114 initializers, and executes guest code
into SDL/NSApp startup. It then stalls forever in an `NSAlert runModal`
because guest `dlopen()` calls go to the **host** dlopen, which rejects the
arm64-only `libSDL3.dylib` / `libdosbox-pure.dylib`
(`incompatible architecture (have 'arm64', need 'x86_64h' or 'x86_64')`).
`hostcall.c` intercepts `dlsym` but not `dlopen`, and `loader.c` only
pre-loads `LC_LOAD_*` deps — runtime-dlopen'd images are never guest-loaded.

Plausible reach today: **load → bind → init → early main/SDL init → error
alert (modal hang). No Neo98 window, no SDL window, no Win98.** Next walls
after a guest-`dlopen` fix would be (in order) guest-defined ObjC classes,
FEX static-JIT execution under a pure interpreter (signals/atomics/perf),
and subprocess spawning of arm64 helpers (§9). Running Windows 98 Setup via
the bundled `qemu-system-i386` helper is unreachable from inside Neo98 under
tl (host `execve` → `bad CPU type`), although that helper parses fine as a
standalone `tl` target.

---

## 1. Artifact identity

Latest release at inspection time (GitHub API, unauthenticated `curl`):

```
tag: v0.2.36   name: Neo98 0.2.36   published_at: 2026-12-26T03:47:30Z
Neo98.dmg                  31293879  https://github.com/horvath456/neo98/releases/download/v0.2.36/Neo98.dmg
Neo98-linux-x64.tar.gz     58969770
Neo98-x86_64.AppImage      52062712
SHA256SUMS / latest.json (update metadata)
```

Release notes state: “**Neo98.dmg** (macOS, Apple silicon): open it and drag
Neo98 onto the Applications folder. Signed with Developer ID and notarized.”
There is **no Intel/universal macOS asset** — the DMG is the only macOS asset.

Downloaded only into `/tmp/neo98-a01`, checksum verified against `SHA256SUMS`:

```
27961839980518306c6c8e68550894ae0eec01b33ff84639d32dceaa4aa7d990  Neo98.dmg   (expected = actual)
31293879 bytes  (29.8 MiB)
```

`hdiutil imageinfo` / `verify`: UDZO (UDIF read-only zlib), CRC32 `$DBE68B6B`
VALID, total bytes 106,323,968, compressed ratio 0.30, not encrypted.
The DMG file itself is unsigned (`codesign: code object is not signed at all`),
as expected for a disk image.

## 2. App bundle structure

Mounted read-only (`hdiutil attach -readonly -nobrowse -mountpoint …`):

```
/Neo98.dmg
├── .background.tiff, .DS_Store
├── Applications -> /Applications
└── Neo98.app  (98M du; 641 regular files, 96.3 MiB summed; 32 Mach-O, 79.9 MiB)
    └── Contents
        ├── Info.plist            (XML plist, 7433 B)
        ├── PkgInfo, _CodeSignature/
        ├── MacOS/
        │   ├── Neo98             20,605,968 B
        │   └── neo98-dock-helper    71,392 B
        ├── Frameworks/           (NOT .framework bundles — loose dylibs)
        │   ├── libSDL2-2.0.0.dylib      558,480 B
        │   ├── libSDL3.dylib          2,574,528 B
        │   ├── libdosbox-pure.dylib   3,712,768 B
        │   └── libunicorn.2.dylib     1,096,016 B
        └── Resources/            (70M)
            ├── Neo98.layout (2.1 MB), Neo98.icns, COPYING, THIRD_PARTY.md
            ├── LICENSES/  (46 files: FEX, Unicorn, SDL2, sdl2-compat, SDL3,
            │              DOSBox-Pure, glslang, musl, …)
            ├── release.json  → {"version":"0.2.36","platform":"macos-arm64"}
            ├── CAMERA.EXE, NEO98HW.EXE, NEO98FF.DLL, NEO98CAP.DRV (Win98-side files)
            ├── setup/tools/*.py  (Win98 install assistants, run by bundled Python)
            └── toolkit/          (67M — standalone helper programs, NOT linked into Neo98)
                ├── bin/qemu-system-i386 (24,276,640 B, QEMU 11.1.3 per manifest.json)
                ├── bin/tesseract (94,080 B), cabextract (122,560 B), mtools (219,712 B,
                │   + mcopy/mdel/mdir/mformat/mmd symlinks → mtools)
                ├── Frameworks/ (19 dylibs: libglib-2.0, libpixman-1.0, libtesseract.5,
                │   libleptonica.6, libarchive.13, libpng16, libtiff.6, libjpeg.8, …)
                └── python/bin/python3.12 (18,153,088 B, CPython 3.12.16
                    python-build-standalone aarch64) + python3.12 stdlib tree
```

`THIRD_PARTY.md` (in-bundle) confirms the architecture: “FEX — Translating x86
code to ARM64”, “Unicorn — Running 16-bit code, and as a second CPU backend”,
“DOSBox Pure — DOS programs”, “SDL (**SDL 3 with sdl2-compat on the Mac**) —
Window, input, sound”, and for the toolkit: “Neo98 starts them as programs;
they are not linked into Neo98” (QEMU runs Win98 Setup once; mtools/cabextract/
tesseract/Python support setup).

Info.plist highlights (`plutil -p`): `CFBundleExecutable=Neo98`,
`CFBundleIdentifier=at.andreas-horvath.neo98`, `CFBundleShortVersionString=0.2.36`,
`CFBundleVersion=ffd17b6`, `NSPrincipalClass=NSApplication`,
`LSMinimumSystemVersion=13.0` (**but see §4 — every Mach-O says minos 15.0**),
document types for `.exe/.com/.scr/.bat/.lnk/.pif/.iso/.cue`, camera/mic/location
usage strings.

## 3. Mach-O inventory — everything is thin arm64, nothing x86_64

`file` + `lipo -info` over all 32 Mach-O files (2 executables in MacOS, 4 dylibs
in Frameworks, 19 toolkit-Frameworks dylibs, 4 toolkit binaries, python3.12,
2 python extension modules): **every single one is
`Mach-O 64-bit … arm64`, non-fat.** No x86_64 slice exists anywhere in the DMG,
so on this Intel host the bundle can only ever run through translation (tl),
never natively. Examples:

```
Contents/MacOS/Neo98: Mach-O 64-bit executable arm64
  MH_MAGIC_64 ARM64 ALL 0x00 EXECUTE ncmds=40 sizeofcmds=5488
  NOUNDEFS DYLDLINK TWOLEVEL WEAK_DEFINES BINDS_TO_WEAK PIE MH_HAS_TLV_DESCRIPTORS
Contents/Frameworks/libunicorn.2.dylib: Mach-O 64-bit dynamically linked shared library arm64 (DYLIB, 17 cmds)
Contents/Resources/toolkit/bin/qemu-system-i386: Mach-O 64-bit executable arm64 (EXECUTE, 24 cmds)
Contents/Resources/toolkit/python/bin/python3.12: Mach-O 64-bit executable arm64 (EXECUTE, 23 cmds)
lipo -info (all 32): "Non-fat file: … is architecture: arm64"
```

## 4. Main executable (`Contents/MacOS/Neo98`, 20.6 MB) in detail

`otool -l` load-command census (40 cmds): 5×`LC_SEGMENT_64`, 22×`LC_LOAD_DYLIB`
(no weak/reexport/upward), 1×`LC_RPATH`, 1×`LC_MAIN`, 1×`LC_BUILD_VERSION`,
1×`LC_DYLD_CHAINED_FIXUPS`, 1×`LC_DYLD_EXPORTS_TRIE`, 1×`LC_FUNCTION_STARTS`,
1×`LC_DATA_IN_CODE`, 1×`LC_SYMTAB`, 1×`LC_DYSYMTAB`, 1×`LC_CODE_SIGNATURE`,
1×`LC_LOAD_DYLINKER`, 1×`LC_UUID`, 1×`LC_SOURCE_VERSION`.

`LC_LOAD_DYLIB` (22) — only three are non-system:

```
@rpath/libunicorn.2.dylib
/usr/lib/libz.1.dylib
@rpath/libSDL2-2.0.0.dylib
/System/Library/Frameworks/Cocoa.framework/Versions/A/Cocoa
/System/Library/Frameworks/Metal.framework/…  Foundation, AppKit, QuartzCore,
UniformTypeIdentifiers, CoreWLAN, CoreLocation, IOKit, AVFoundation, CoreMedia,
CoreVideo, Hypervisor, CoreFoundation, CoreGraphics, CoreServices
/usr/lib/libc++.1.dylib
/usr/lib/libSystem.B.dylib
/usr/lib/libobjc.A.dylib
LC_RPATH: @executable_path/../Frameworks
LC_BUILD_VERSION: platform 1 (macOS), minos 15.0, sdk 15.5
LC_MAIN: entryoff 0x1a00   (entry = 0x100000000+0x1a00)
LC_CODE_SIGNATURE: dataoff 20426896, datasize 179072
```

Segments: `__PAGEZERO` (4 GiB, skipped by any loader), `__TEXT`
(vmaddr 0x100000000, vmsize 0x838000, r-x, 14 sects incl. `__text` 7.6 MB,
`__stubs`, `__objc_stubs`, `__init_offsets` 448 B, `__objc_methlist`,
`__gcc_except_tab`, `__const`, `__cstring`, `__objc_classname/methname/methtype`,
`__unwind_info`, `__eh_frame`), `__DATA_CONST` (0x100838000, 0x1b4000, rw-,
12 sects incl. `__got`, `__cfstring`, `__objc_classlist` 136 B = ~17 classes,
`__objc_protolist`, `__objc_superrefs`, …), `__DATA` (0x1009ec000,
vmsize 0x1ce4000 ≈ 29 MB vs filesize 0x8b8000 — `__bss` 19 MB + `__common`
1.7 MB; incl. `__objc_const/selrefs/ivar/data`, `__thread_vars` 336 B,
`__thread_data` 12 B, `__thread_bss` 632 B), `__LINKEDIT` (r--, not loaded
with code).

Chained fixups (parsed from the payload; `dyld_info` agrees):
`fixups_version=0, starts_offset=32, imports_count=2779, imports_format=2`
(`dyld_chained_import_addend`), `symbols_format=0` (uncompressed);
per-segment `pointer_format=6` = **DYLD_CHAINED_PTR_64_OFFSET**,
`page_size=16384` (16K pages), segments 2/3 (`__DATA_CONST`/`__DATA`) carry
fixups. CPU subtype is `ALL` (plain arm64, **not** arm64e) — no authenticated
(PAC) pointers. The same format-6/16K profile holds for libunicorn
(imports_format 1, 73 imports), libSDL2 (1, 40), libSDL3 (1, 621),
libdosbox-pure (1, 212) and `qemu-system-i386` (1, 591). Only `python3.12`
differs: no chained fixups at all — classic `LC_DYLD_INFO_ONLY` bind streams.

Undefined imports of the main binary (`nm -u`, 809 lines): heavy ObjC/AppKit
(`_OBJC_CLASS_$_NSApplication/NSWindow/NSView/…`, `_objc_msgSend`,
`_class_addMethod`, `___objc_personality_v0`), Metal/CoreGraphics/AVFoundation/
CoreLocation/CoreWLAN, `_hv_vm_create/_hv_vcpu_run/…` (Hypervisor),
`_mach_vm_remap`, `_os_sync_wait_on_address*` (futex-like), `_sys_icache_invalidate`,
`_pthread_jit_write_protect_np`, `_sigaction/_signal/_pthread_sigmask`,
`_mmap/_mprotect/_munmap`, `_dlopen/_dlsym`, `_fork/_execve/_posix_spawn`,
`__tlv_bootstrap/__tlv_atexit`. No `_pthread_key_create/_pthread_once` in main
itself (those appear in FEX/Unicorn helper code paths at runtime).

## 5. Bundled libraries: who links whom

| Image | Arch | `LC_LOAD_DYLIB` (non-system) | RPATH | How Neo98 reaches it |
|---|---|---|---|---|
| `MacOS/Neo98` | arm64 exec | `@rpath/libunicorn.2.dylib`, `/usr/lib/libz.1.dylib`, `@rpath/libSDL2-2.0.0.dylib` + 19 system | `@executable_path/../Frameworks` | — (main) |
| `MacOS/neo98-dock-helper` | arm64 exec | — (AppKit/Foundation/libobjc only) | — | spawned helper (dock icon), standalone-parseable |
| `Frameworks/libunicorn.2.dylib` | arm64 | — (libSystem only) | `@loader_path` | **LC_LOAD guest dep** |
| `Frameworks/libSDL2-2.0.0.dylib` | arm64 | — (AppKit/libSystem/ApplicationServices/CoreFoundation/Foundation/libobjc) | `@loader_path` | **LC_LOAD guest dep**; it is the **sdl2-compat shim** (`LICENSES/sdl2-compat-2.32.70.txt` in bundle; strings: `sdl2-compat: Leaking SDL3 library…`, `Failed loading SDL3 library.`) |
| `Frameworks/libSDL3.dylib` | arm64 | — (22 system fws, 2 weak) | `@loader_path` | **dlopen'd by sdl2-compat** at SDL_Init: candidate strings in libSDL2 include `@loader_path/libSDL3.dylib`, `@executable_path/libSDL3.dylib`, `…/SDL3.framework/Versions/A/SDL3`, `libSDL3.dylib` |
| `Frameworks/libdosbox-pure.dylib` | arm64 | — (libc++/libSystem only) | `@loader_path` | **dlopen'd by main** (libretro core): candidate path strings `../Frameworks/libdosbox-pure.dylib`, `/Frameworks/libdosbox-pure.dylib`, then copied to `$TMPDIR/neo98-dos-core-%d-%u.dylib` (`the DOS machine could not be copied to %s` / `could not be loaded`) and driven via `dlsym` (`retro_init`, `retro_run`, …) |
| `toolkit/bin/qemu-system-i386` | arm64 exec | `@rpath/libpixman-1.0.dylib`, `@rpath/libglib-2.0.0.dylib`, `libz` + CoreFoundation/IOKit | `@executable_path/../Frameworks` (= toolkit/Frameworks) | **separate process** (execve/NSTask/posix_spawn from Neo98; fallback string `brew install qemu mtools cabextract tesseract`) |
| `toolkit/bin/python3.12`, `cabextract`, `mtools`, `tesseract` | arm64 exec | system libs only (+ tesseract: libtesseract/libleptonica/libarchive/libcurl/Accelerate) | python: `@executable_path/../lib` | **separate processes** (setup assistants in §2) |

**FEX is statically linked into the main binary** — there is no `libFEX*.dylib`
in the bundle. Evidence: main-binary symbols `FEXCore::Context/CPU::Arm64JITCore/
IR::OpDispatchBuilder…` (full C++ mangled RTTI in `nm`/`strings`), strings
`FEXCPU …`, `NEO98_FEX_*` env knobs, `FexCpu`/`UnicornCpu` backends,
`16-bit code … FEXCore runs flat 32-bit code only, NEO98_CPU=unicorn runs it`,
and in-bundle `LICENSES/FEX-*.txt`, `FEX-vixl-LICENCE.txt`. FEX's ARM64 JIT
therefore emits arm64 machine code *inside* the guest main image at runtime.
Unicorn2 is the only CPU-emulation component shipped as a dynamic guest dep;
QEMU is not linked into Neo98 at all.

## 6. Code signature & entitlements

All inspected binaries: Developer ID, hardened runtime, notarized ticket
accepted by Gatekeeper:

```
$ codesign -dvvv --entitlements - Neo98.app/Contents/MacOS/Neo98
Identifier=at.andreas-horvath.neo98   Format=app bundle with Mach-O thin (arm64)
CodeDirectory v=20500 flags=0x10000(runtime)   Hash type=sha256
Authority=Developer ID Application: Andreas Horvath (8YFB2K2ZRF)
Authority=Developer ID Certification Authority / Apple Root CA
Timestamp=26. Dec 2026 at 04:37:46   TeamIdentifier=8YFB2K2ZRF   Runtime Version=15.5.0
[Dict]
  com.apple.security.cs.allow-jit = true
  com.apple.security.cs.allow-unsigned-executable-memory = true
  com.apple.security.cs.disable-library-validation = true
  com.apple.security.device.audio-input = true
  com.apple.security.device.camera = true
  com.apple.security.hypervisor = true
$ spctl -a -t execute -vvv Neo98.app
Neo98.app: accepted / source=Notarized Developer ID / origin=Developer ID Application: Andreas Horvath (8YFB2K2ZRF)
```

`codesign --verify --deep --strict` fails only on DMG detritus
(`Disallowed xattr com.apple.FinderInfo` from `.DS_Store` in the image) —
irrelevant to tl, whose loader never inspects `LC_CODE_SIGNATURE` (§7).
`qemu-system-i386` carries only `allow-jit`; `libunicorn/libSDL2/libSDL3/
libdosbox-pure/neo98-dock-helper` carry no entitlements (runtime flag only).
The main binary's `allow-jit` + `allow-unsigned-executable-memory` +
`disable-library-validation` are exactly what FEX (in-process JIT) and the
dlopen'd libretro core need on Apple Silicon; under tl they are inert (§7.9).

Minimum macOS: `LC_BUILD_VERSION` minos **15.0** / sdk 15.4–15.5 for main,
both dylibs, qemu, cabextract, mtools, dock-helper; `tesseract` minos 15.8.2;
`python3.12` minos 11.0. (Info.plist's `13.0` is stale.) Host 15.8.5 satisfies
all of them; tl's loader ignores the field anyway.

## 7. What tl's `loader.c` can / cannot handle here

Line refs are to `TranslationLayer/src/loader.c` (544 lines) unless noted.

| Neo98 feature | Loader support | Evidence |
|---|---|---|
| Thin arm64 `MH_MAGIC_64`, single-arch | ✅ `load_file` L42–47 accepts thin, rejects non-arm64 cputype; fat-arm64 slice pick (L32–41) unused here | All 32 images parse (`tl info` exit 0, §8) |
| `.app` bundle entry | ✅ via `main.c:resolve_app_path` (L80–99) reading XML Info.plist `CFBundleExecutable` | `tl info Neo98.app` ≡ `tl info …/MacOS/Neo98` |
| `LC_MAIN` entry | ✅ L95–108 (`entryoff` + `__TEXT` vmaddr) | entry `0x100001a00` on main |
| `LC_SEGMENT_64` incl. `__PAGEZERO` skip, `__LINKEDIT`, oversized `__DATA` bss | ✅ `map_guest` L253–278: reserve span, mmap RW, memcpy filesize, mprotect initprot, `add_region`; anon zero-fill covers `__bss/__common` | 5 segs main / 3–4 deps all mapped in run1 log |
| `LC_DYLD_CHAINED_FIXUPS`, **pointer_format 6 (PTR_64_OFFSET)**, 16K pages, imports_format 1+2 | ✅ `apply_chained` L170–232 handles fmt 2/6 + fmt 1/9/12, MULTI starts, reads `seg->page_size` (16K) from header; imports fmt 1/2/3 (L181–185) | Neo98/deps are *all* fmt6/16K; run1: `dep binds ok=1` ×3, then main binds → inits. No `unsupported chained` errors |
| Classic `LC_DYLD_INFO` bind/rebase streams | ✅ exists L126–168, but **threaded-bind opcodes rejected** (L146) | Unused by main/deps (chained only, `bind=0` in logs). Only python3.12 uses classic binds — and it's a separate process anyway |
| `LC_DYLD_EXPORTS_TRIE` | ✅ `trie_walk` L286–313 + `register_exports_current` L314–331 (registers `_`-prefixed alias too) | run1: main 6536 syms, unicorn 1889, SDL2 837 registered |
| `LC_LOAD_DYLIB` (+WEAK/REEXPORT/UPWARD, L80–83) | ✅ collected, cap **32 libs** (`g_libs[32]`, tl.h:87) | Main has 22 — fits |
| System-lib filtering + host resolution | ✅ `is_system_libname` L451–453 (frameworks/libSystem/libobjc/libc++/libgcc skipped as guest); `hostcall.c:resolve_symbol` L60–109: guest-export lookup first, then host `dlopen`/`dlsym(RTLD_DEFAULT)` per-lib, else stub-0 | run2: 2784 resolve lines = 705 host + 2079 guest; only 9 unresolved (§8) |
| `@rpath`, `@loader_path`, `@executable_path`, `../lib` fallbacks | ✅ `find_guest_lib` L482–495; `LC_RPATH` cap 16 (L79) | Main `@executable_path/../Frameworks` → found unicorn/SDL2 in `Contents/Frameworks` (run1 `cand=…/Frameworks/libunicorn.2.dylib`) |
| Recursive basename search (depth 6) | ⚠️ works, but too eager: **follows the DMG's `Applications -> /Applications` symlink** | run1: `/usr/lib/libz.1.dylib` (cache-only on macOS 15, `access()` fails) resolved by searching from bundle root through that symlink to **`/Applications/Linphone.app/Contents/Frameworks/libz.1.2.13.dylib`** and guest-loading an unrelated app's arm64 zlib. Harmless here (zlib ABI), but nondeterministic; from an extracted copy without the symlink it would instead skip libz and let host dlopen resolve it from the dyld cache (verified host dlopen of `/usr/lib/libz.1.dylib` works) |
| Dep caps: snaps 64, loaded 128, inits/image 256, total inits 512 | ✅ ample | Neo98 needs 3 guest deps, 114 inits total (main `__init_offsets` = 112 of them) |
| TLS descriptors (`__thread_vars/data/bss`, `MH_HAS_TLV_DESCRIPTORS`) | ✅ `scan_tlv_image` L332–360 (main via main.c:117, deps via `dep_phase2`), `__tlv_bootstrap` special-cased in hostcall L64 | 14 descriptors in main; not a loader blocker |
| `__init_offsets` / `__mod_init_func` ctors, `LC_ROUTINES_64` | ✅ main.c L154–176, dep_phase2 L432–446 | 114 inits enumerated and run (run1 DEBUG list) |
| ObjC sections (`__objc_classlist/methlist/…`) | ◐ mapped as plain data (loader is ObjC-agnostic) | Runtime class registration is a hostcall/interpreter matter, not loader — see §9 |
| `LC_BUILD_VERSION` (minos/sdk), `LC_CODE_SIGNATURE`, entitlements, `LC_FUNCTION_STARTS`, `LC_ENCRYPTION_INFO`… | ✅ ignored (`default:` L91) — no minos rejection, no codesign/library-validation checks | Favorable: minos 15.0 and Developer-ID/runtime signing never gate tl |
| **Runtime `dlopen` of guest dylibs** (SDL3 via sdl2-compat; libdosbox-pure libretro core) | ❌ **not in loader at all**; `hostcall.c` has **no `dlopen` special case** (only `dlsym` L696–701, which does consult `guest_sym_lookup` — but the image was never loaded, so nothing to find). Generic host call → host dlopen | Host: `dlopen(…/libSDL3.dylib): mach-o file, but is an incompatible architecture (have 'arm64', need 'x86_64h' or 'x86_64')` (verified for SDL3, dosbox-pure, unicorn). This is the first hard wall (§8) |
| Child-process helpers (qemu/python/mtools/…) via `_execve/_posix_spawn/NSTask` | ❌ no exec interception in hostcall (generic host call) | Host: `zsh: bad CPU type in executable: …/qemu-system-i386` (verified, also python3.12). Each helper *alone* parses under `tl info` (qemu/python/cabextract/mtools/tesseract all exit 0), but Neo98 cannot launch them |

## 8. Empirical tl runs (bounded, evidence)

`tl` binary already built in the project (`TranslationLayer/tl`, same file
serves as `tl-info`/`tl-run`). All runs: `HOME=/tmp/neo98-a01/home`,
cwd `/tmp/neo98-a01/runlog`, hard timeouts.

**(a) `tl info`** — exit 0 on the `.app`, the main binary, both dylibs,
libdosbox-pure, libSDL3, dock-helper, qemu, python3.12, cabextract, mtools,
tesseract. Main header excerpt:

```
file: …/Neo98.app/Contents/MacOS/Neo98
arch: arm64 (cputype 0x100000c subtype 0)   entry: 0x100001a00
  __TEXT vmaddr=0x100000000 vmsize=0x838000 initprot=5 nsects=14
  __DATA_CONST vmaddr=0x100838000 vmsize=0x1b4000 initprot=3 nsects=12
  __DATA vmaddr=0x1009ec000 vmsize=0x1ce4000 filesize=0x8b8000 initprot=3 nsects=10
chained fixups: 2779 imports
library: @rpath/libunicorn.2.dylib / /usr/lib/libz.1.dylib / @rpath/libSDL2-2.0.0.dylib / …
```

**(b) Run 1** (`TL_MAX_STEPS=3000000 TL_DEBUG_INITS=1`, 25 s budget): loader
phases all succeed, then process dies with SIGABRT (-6) during initializers
with no `initializer … failed` line:

```
DEBUG exports registered: 6536 total guest syms=6536                       (main self-exports)
DEBUG dep install=@rpath/libunicorn.2.dylib cand=…/Frameworks/libunicorn.2.dylib → mapped, 1889 syms
DEBUG dep install=/usr/lib/libz.1.dylib cand=/Applications/Linphone.app/Contents/Frameworks/libz.1.2.13.dylib → mapped, 104 syms   (§7 quirk)
DEBUG dep install=@rpath/libSDL2-2.0.0.dylib cand=…/Frameworks/libSDL2-2.0.0.dylib → mapped, 837 syms
DEBUG dep applying binds chained=… bind=0 / DEBUG dep binds ok=1   (×3)
DEBUG slide=0x8680000 actual=0x108680000 prefbase=0x100000000 ninits=114
DEBUG init[0]=0x10af88750 … init[113]=0x108daaaa0
→ exit -6 (SIGABRT), stderr ends after the init list
```

**(c) Run 2** (`TL_TRACE_IMPORTS=1 TL_MAX_STEPS=20000000`, 30 s timeout —
killed by timeout, i.e. still running): gets *further* than run 1 (step
budget is per-`run_interp` call). 2784 import resolutions (705 host —
frameworks/libSystem/libobjc via host dlopen of the x86_64 slices in the
dyld cache; 2079 guest — main's own exports + unicorn/SDL2/zlib exports,
incl. statically-linked libc++ symbols binding to guest addresses).
Only 9 unresolved imports, all Hypervisor vCPU accessors → stub returning 0:

```
tl-run: unresolved import _hv_vcpu_get_reg -> stub returning 0
        _hv_vcpu_get_simd_fp_reg, _hv_vcpu_get_sys_reg, _hv_vcpu_set_reg,
        _hv_vcpu_set_simd_fp_reg, _hv_vcpu_set_sys_reg,
        _hv_vcpu_set_vtimer_mask, _hv_vcpu_set_vtimer_offset, _hv_vcpus_exit
```

Guest execution then reaches, in order (tail of run2.err, verbatim):

```
tl-run: call getenv(0x1098201c8,…)  ×2
tl-run: call dlopen(0x1098201f2,0x6,…)  ×5
tl-run: call getuid / getpwuid / snprintf(buf,0x200,fmt,…)
tl-run: call dlopen(0x10a05d3f0,0x6,…)        (snprintf-constructed path)
tl-run: call dlopen(…) ×2                      (8 host dlopens total, all arm64 → NULL)
tl-run: call TransformProcessType(0x10a05d648,0x1,…)
tl-run: msgSend sharedApplication recv=0x7ff844024ce0
tl-run: msgSend setActivationPolicy: / finishLaunching / activateIgnoringOtherApps:
tl-run: call objc_alloc_init(0x7ff844024bc8,…)   (host NSAlert class)
tl-run: msgSend setAlertStyle: / setMessageText: / stringWithCString:encoding: / setInformativeText:
tl-run: msgSend runModal recv=0x7fd915106b60   ← blocks here; 30 s timeout kill
```

Interpretation: the getenv/dlopen×8 sequence with a home-dir-constructed
path matches sdl2-compat's SDL3 search (its in-binary candidate list, §5);
every host dlopen returns NULL (arch mismatch, §7). Execution proceeds
into host NSApp setup (host ObjC classes resolve and message fine through
tl's `objc_msgSend` bridging in hostcall.c) and ends in a modal NSAlert
`runModal` that never returns in this environment. Whatever the alert
text is (SDL3-load failure is the consistent reading), Neo98 never reaches
`SDL_Init` success, its own window, or the libdosbox-pure dlopen.

Caveat: run1 SIGABRT vs run2 progress differ only by step budget/tracing —
both confirm loader+bind+init success; neither reaches a Neo98 window.

## 9. Walls beyond the loader (ranked)

1. **Guest `dlopen` (first wall, reached in run2).** Fix shape: intercept
   `dlopen` in hostcall like `dlsym` (hostcall.c:696), guest-load the arm64
   image via the existing `dep_phase1/2` machinery, register exports, return
   a guest handle; `dlsym` then already resolves guest symbols. This unblocks
   libSDL3 (SDL2-compat) and libdosbox-pure (libretro core, incl. its
   copy-to-`$TMPDIR/neo98-dos-core-*.dylib` step — note the copy itself is a
   plain file copy and works). SDL3's own imports are all system frameworks,
   its chained format-6 binds are loader-supported, and `tl info` parses it.
2. **Guest-defined ObjC classes.** Loader maps `__objc_*` sections fine, but
   per project status guest-defined classes return nil in the runtime.
   Neo98 defines its own NSView/NSWindow/NSApplication subclasses (main
   `__objc_classlist` ~17 classes; SDL3 defines many more), so its window
   path will hit this immediately after wall 1. (Host classes worked in
   run2 — `sharedApplication`, `NSAlert` — because those are host objects.)
3. **FEX (static) under a pure interpreter.** FEX emits arm64 JIT code;
   tl would *interpret* those bytes (hostcall strips `PROT_EXEC`/`MAP_JIT`
   on guest `mmap`, hostcall.c:576–596; `mprotect` is registry-only no-op,
   L598–601; `pthread_jit_write_protect_np` returns 1, L607–609) — feasible
   in principle, but: FEX's `SignalDelegator` installs guest `SIGSEGV`
   handlers for SMC/page faults via `_sigaction` (generic host call → host
   would dispatch to an ARM byte-stream as if x86 code); guard-page SMC
   detection can't fire with no-op `mprotect`; interp atomics and
   `_os_sync_wait_on_address`/futex waits, pthread keys/once, and
   `_mach_vm_remap` are partial per project status. Expect correctness
   stalls long before perf is even measured.
4. **Unicorn backend** is loader-ready (guest dep binds today) but is only
   Neo98's secondary/16-bit path; its threads/atomics face the same
   hostcall limits, and pure-interpreter Unicorn-on-interpreter is doubly slow.
5. **Hypervisor path** (`hv_vm_create` + `hv_vcpu_*`): host Intel HVF cannot
   run arm64 vCPUs; 9 `hv_vcpu_*` imports already stub to 0 in run2. This
   path serves ARM64 guest programs, not Win98 — Neo98 appears to degrade
   with a dialog (`ARM64 machine: hv_vm_create failed …`), so non-fatal but
   noisy; also needs the `hypervisor` entitlement story on Apple Silicon,
   which tl (Intel host process) doesn't have.
6. **Subprocess helpers unreachable** (§7): Win98 *Setup* relies on
   `qemu-system-i386` + python/mtools/cabextract/tesseract child processes.
   Even standalone-under-tl, qemu-system-i386 (24 MB, fmt6 chained, guest
   deps libpixman/libglib present in toolkit/Frameworks) interpreted in pure
   software would be extraordinarily slow; python3.12's classic (possibly
   threaded) binds are the one untested loader corner (`tl info` parses it;
   bind application not exercised).
7. **Performance.** No JIT in tl exists today (project statement). Neo98's
   workload is a JIT-translator (FEX) + x86 emulator (Unicorn/QEMU) + SDL
   video/audio/media stack, all interpreted instruction-by-instruction.
   Even if walls 1–3 fell, reaching an interactive Win98 desktop at usable
   speed is implausible without a tl JIT.

## 10. Bottom line for loader work

Nothing in `loader.c` needs changing for Neo98's main image shape: thin
arm64, `LC_MAIN`, fmt6/16K chained fixups, exports trie, `@rpath` guest deps,
TLS descriptors, 114 inits — all handled and empirically exercised. The
actionable gaps are in `hostcall.c` (guest `dlopen` interception; then
ObjC-class registration, signal/atomics completeness) and in process
spawning (exec of arm64 helpers), not in Mach-O loading. The recursive
basename search following the DMG's `Applications` symlink (§7) is worth a
guard (don't follow symlinked dirs outside the bundle, or skip `libz`-style
absolute system paths when the file is dyld-cache-only), but it did not
block this run.

*Method note:* all evidence from `/tmp/neo98-a01/Neo98.dmg` (sha256 above)
via `hdiutil imageinfo/verify/attach -readonly`, `file`, `lipo -info`,
`otool -hv/-L/-l`, `dyld_info`, `nm -u`, `codesign -dvvv --entitlements -`,
`spctl`, `plutil -p`, a hand parser for chained-fixup headers
(pointer_format/imports_format), and bounded `tl info`/`tl run` executions
(logs in `/tmp/neo98-a01/runlog/run1.err`, `run2.err`). No Amdora source was
modified; `/tmp/neo98` was not touched.
