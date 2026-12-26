# 19 — Cross-building an arm64 Neo98.app on this Intel Mac

Host (probed 2026-12-26): Intel Core i7-9750H (6c/12t, 64 GB RAM), macOS 15.8.5
(24H350), Homebrew Intel prefix `/usr/local` (brew 7.0.22). Xcode CLT clang 17,
SDK MacOSX 15.5. Disk: 1.8 TiB free on Data. `/tmp/neo98` treated as READ-ONLY
(original untouched except probes in `/tmp/neo98-a19`).

**Verdict:** Feasible without a full rewrite. `python3 neo98.py app` on darwin
*does not* go through the arch gate that `build`/`run` hit, and every heavy
component (FEX, Unicorn, DOSBox Pure) is already built from pinned source by
Neo98's own scripts — they just need the compiler to target arm64. The three
real problems are: (1) no `-arch` anywhere in the direct clang builds, (2) FEX
keys off `CMAKE_SYSTEM_PROCESSOR`, (3) DOSBox hardcodes `/usr/bin/clang++`.
SDL is the only external link-time library and arm64 Homebrew bottles for it
work after a prefix relocation (verified end-to-end below).

## Verified probes (this host, /tmp/neo98-a19)

| Probe | Result |
|---|---|
| `clang -arch arm64` (Apple clang 17) | Works; produces arm64 Mach-O. |
| `CCC_OVERRIDE_OPTIONS="-arch arm64"` | **Dead end** — Apple clang prints `Unrecognized edit: -arch`, output stays x86_64. Do not use. |
| `-arch arm64` appended to `--target=i686-pc-windows-msvc` / `aarch64-pc-windows-msvc` compiles | Harmless: clang warns "argument unused during compilation", COFF object still correct arch. |
| Tiny CMake project + wrapper clang (`-arch arm64`) + `CMAKE_OSX_ARCHITECTURES=arm64` env or `-DCMAKE_SYSTEM_PROCESSOR=arm64` | Configure succeeds ("working compiler — skipped", arm64 test exe never run), builds arm64 exe. `CMAKE_SYSTEM_PROCESSOR` stays `x86_64` with env-only; explicit `-D` sets `arm64`. |
| Same exe run on Intel | `bad CPU type in executable` — arm64 outputs cannot be smoke-run here. |
| `brew fetch --bottle-tag=arm64_sequoia sdl2` on Intel brew | Downloaded **source** tarball, not the bottle. `--os=macos --arch=arm` fails: 404 on `packages.arm64_macos.jws.json`. Use GHCR directly (below). |
| GHCR blob download `sdl2-compat` arm64_sequoia (627 KB) + `sdl3` (1.5 MB) | Works with anonymous token flow; sha256 matches formula bottle block. Both `file` = arm64. |
| Bottle install names | Relocatable template: `@@HOMEBREW_PREFIX@@/opt/sdl2-compat/lib/libSDL2-2.0.0.dylib` (placeholder = 19 chars). `libSDL2` rpath `@loader_path/../../../../opt/sdl3/lib` assumes Cellar layout. |
| Relocation to short prefix `/tmp/armbrew` (13 chars) | `install_name_tool -id` rewrite fits (52 ≤ 59 chars), `sed` on `sdl2-config` works, arm64 test exe links via rewritten lib and records the new install name. Re-sign with `codesign -f -s -` after rewrite. |
| Unicorn pinned CMakeLists (rev 8028ec4) host-arch detection | From compiler macros (`${CMAKE_C_COMPILER} -dM -E -` → `__aarch64__`), **not** `CMAKE_SYSTEM_PROCESSOR`. Honors `$ENV{ARCHFLAGS}="-arch arm64"` → sets `CMAKE_OSX_ARCHITECTURES` before `project()`. Trap: lines 28–31 force `/usr/bin/cc` if `CMAKE_C_COMPILER` unset → then macro probe sees `__x86_64__`. `CC` must be the wrapper. |
| FEX pinned CMakeLists (rev e2f973f) lines 89+ | `string(TOLOWER ${CMAKE_SYSTEM_PROCESSOR} …)` → `ARCHITECTURE_x86_64` on this host. **Needs** `-DCMAKE_SYSTEM_PROCESSOR=arm64`. |

## Dependency matrix

### Must be arm64 (link-time / shipped in the app)

| Dep | How Neo gets it | Cross method |
|---|---|---|
| **SDL2** (`-lSDL2` via `sdl2-config`, native_app.py:764–765) + **SDL3** (runtime dlopen by sdl2-compat; mac_app.py:225–234) | Homebrew `sdl2` (= sdl2-compat 2.32.76) + `sdl3` 3.4.22 bottles. sdl3 has **no runtime deps** (build only). | arm64_sequoia bottles via GHCR into scratch prefix (Step 2). Fallback §8. |
| **FEXCore** static libs | `tools/build_fex_host.py` builds pinned FEX from source (cmake_arguments:46–57). Always linked on macOS unless `NEO98_WITH_FEX=0`. | Wrapper clang + patched cmake args (SYSTEM_PROCESSOR). |
| **libunicorn.2.dylib** | `tools/build_unicorn_host.py` builds pinned Unicorn (i386 guest only) from source, patched. | Wrapper clang via `CC` env + `ARCHFLAGS` (macro detection). |
| **libdosbox-pure.dylib** | `tools/build_dosbox_pure.py` compiles 109 TUs, `CXX='/usr/bin/clang++'` hardcoded (:78). | Patch FLAGS + link line to add `-arch arm64` (wrapper cannot intercept absolute path). |
| Dock helper exe (native_app.py:912–925), host binary, all runtime objects | Direct `clang++` calls, no `-arch` anywhere in FLAGS/FAST_FLAGS. | Wrapper clang/clang++ via `NEO98_LLVM_BIN` (Step 3). |
| zlib `-lz`, Metal/AppKit/Hypervisor/… frameworks | macOS SDK stubs | Multi-arch; fine with `-arch arm64`. Set `MACOSX_DEPLOYMENT_TARGET=13.0` to match Info.plist `LSMinimumSystemVersion`. |

### Build-host only (x86_64 fine — they run during the build)

cmake, ninja, pkg-config; brew **llvm/lld x86_64** (clang driver, `ld.lld`,
`llvm-ar/objcopy/objdump/cxxfilt`, `llvm-dwarfdump`, `dsymutil` for state
layout — all parse arm64 objects from Intel); `lld-link`, `llvm-rc`,
`llvm-dlltool` (emit Windows PE/COFF: host-device EXEs via
`--target=i686-pc-windows-msvc`, arm64 guest SDK via
`--target=aarch64-pc-windows-msvc`); python3 driver + `build/analysis-venv`
(pefile/unicorn/capstone/Pillow wheels — used by import tools; the `app` path
with `NEO98_RUNTIME_CONTENT` barely needs them, but `analysis_python()` in
neo98.py:57–69 still creates the venv); patch/ar/otool/install_name_tool/
codesign/strip/sips/iconutil (system tools, multi-arch). **No glslang/shaderc/
Vulkan on macOS** — Metal objects compile directly (native_app.py:252–263).

## Hardcoded-arch blockers (file:line → fix)

1. **tools/host_build_options.py:24–32** — `resolve()` returns `local=None` on
   darwin/x86_64 → "cross compilation is unavailable". Hit by `build`/`run`/
   `host`/`cli` via neo98.py:523–524. **The `app`/`dmg` darwin path skips it**
   (neo98.py:552–559; `--target`/`--gpu` must stay `auto`). → Use `app`, never
   pass `--target`. (Optional patch §7 if `build` is wanted.)
2. **No `-arch` in any direct compile** — native_app FLAGS/FAST_FLAGS,
   native_build.compile_objects, link_runner/cached_runner,
   build_dock_helper. → Wrapper compilers (Step 3).
3. **tools/build_fex_host.py:46–57** — no OSX arch / system processor.
   → Patch P1.
4. **tools/build_unicorn_host.py:37–40,830** — no arch args; env is
   `dict(os.environ)`, compiler defaults to `/usr/bin/cc` trap (above).
   → `CC=clang CXX=clang++ ARCHFLAGS='-arch arm64'` in shell PATH env; patch
   P3 as belt-and-braces.
5. **tools/build_dosbox_pure.py:78,79–83,2298–2301** — `CXX='/usr/bin/clang++'`,
   no `-arch` in compile FLAGS **or** the `-dynamiclib -flto` link line.
   → Patch P2. (The `__aarch64__` MAP_JIT dynrec code activates correctly once
   really compiling arm64.)
6. **neo98.py:319–339 `tool_environment()`** — prepends `NEO98_LLVM_BIN`
   candidate first, then hardcoded `/opt/homebrew/opt/{llvm,lld}/bin`,
   `/usr/local/opt/{llvm,lld}/bin`, **ahead of the caller's PATH**. A PATH-only
   wrapper loses to brew llvm. → Wrapper dir must be `NEO98_LLVM_BIN`.
7. **native_app.py:764–765** — `sdl2-config` looked up in `os.environ` PATH
   (no `env=`), unlike compiles. → Scratch SDL `bin/` first in shell PATH.
8. **tools/state_layout.py:36** — `DWARFDUMP` defaults to nonexistent
   `/opt/homebrew/opt/llvm/bin/llvm-dwarfdump`. Non-fatal (warning + no saved
   states, native_app.py:524–534) but → set `NEO98_DWARFDUMP` to the x86 brew
   llvm one. state_frames.py:293–296 derives llvm-nm/objdump/symbolizer/
   dsymutil from that dir (CLT lacks llvm-symbolizer → brew llvm required).
9. **tools/mac_app.py:230** — sdl3 fallback paths `/opt/homebrew/opt/sdl3/lib`,
   `/usr/local/...`. With Cellar layout the libSDL2 rpath hit comes first
   (:229–233), so scratch prefix works without sudo. (Alternative: sudo
   `/opt/homebrew` symlink → scratch; not needed.)
10. **tools/setup_toolkit.py** (optional, release-only) — `python_pin()` already
    returns arm64 python (good), but QEMU configure has no cross setup and
    `check()` :311–327 **executes** every bundled tool + `tesseract --version`
    → impossible for arm64 on Intel. → Skip toolkit for v1 (§7).
11. CI-only: `.github/workflows/release.yml:37` `test "$(uname -m)" = arm64`.

No patch needed: `native_x64()` (native_app.py:76–77) is linux-only, so on
darwin/Intel the mac path is already taken — `fiber_aarch64.S`,
`arm64_objects` (Hypervisor), `fex_objects` darwin branch.

## Recipe

Variables used below: `SCRATCH=/tmp/neo98-a19`, `SRC=$SCRATCH/src`,
`P=/tmp/armbrew` (**prefix string ≤19 chars** so install-name rewrites fit;
`/tmp/armbrew` = 13). Adjust versions by re-reading the formula (Step 2 does
this programmatically).

### Step 0 — x86_64 build-host tools (Intel brew)

```sh
brew install llvm lld cmake ninja pkg-config   # compilers/tools that RUN here
# sdl2 x86_64 bottle is NOT needed; arm64 SDL comes from Step 2.
xcode-select -p   # CLT present (probed: /Library/Developer/CommandLineTools)
```

### Step 1 — writable source copy (never build in /tmp/neo98)

```sh
export SCRATCH=/tmp/neo98-a19 SRC=/tmp/neo98-a19/src P=/tmp/armbrew
mkdir -p "$SCRATCH"
cp -Rc /tmp/neo98 "$SRC"        # build writes third_party/ and build/ (64 MB)
```

### Step 2 — arm64 SDL2 + SDL3 bottles into scratch prefix (verified)

```sh
get_bottle() {  # $1=formula (also GHCR repo leaf)  $2=version
  local f=$1 v=$2 sha tok
  sha=$(curl -s "https://raw.githubusercontent.com/Homebrew/homebrew-core/HEAD/Formula/s/$f.rb" \
        | grep 'arm64_sequoia:' | grep -oE '"[0-9a-f]{64}"' | tr -d '"')
  tok=$(curl -s "https://ghcr.io/token?service=ghcr.io&scope=repository:homebrew/core/$f:pull" \
        | python3 -c 'import json,sys;print(json.load(sys.stdin)["token"])')
  curl -sL -H "Authorization: Bearer $tok" -o "$SCRATCH/$f-arm64.tar.gz" \
    "https://ghcr.io/v2/homebrew/core/$f/blobs/sha256:$sha"
  echo "$sha" | grep -q "$(shasum -a 256 < "$SCRATCH/$f-arm64.tar.gz" | awk '{print $1}')" \
    || { echo "SHA MISMATCH $f"; return 1; }
}
# versions as probed 2026-12-26; refresh with: brew info --json=v2 sdl2 sdl3
get_bottle sdl2-compat 2.32.76
get_bottle sdl3 3.4.22

rm -rf "$P"; mkdir -p "$P/Cellar" "$P/opt"
tar xzf "$SCRATCH/sdl2-compat-arm64.tar.gz" -C "$P/Cellar"
tar xzf "$SCRATCH/sdl3-arm64.tar.gz"         -C "$P/Cellar"
chmod -R u+w "$P/Cellar"    # bottles are read-only; install_name_tool needs w
ln -s ../Cellar/sdl2-compat/2.32.76 "$P/opt/sdl2-compat"
ln -s ../Cellar/sdl3/3.4.22          "$P/opt/sdl3"
ln -s Cellar/sdl2-compat/2.32.76/lib     "$P/lib"
ln -s Cellar/sdl2-compat/2.32.76/include "$P/include"
ln -s Cellar/sdl2-compat/2.32.76/bin     "$P/bin"     # top-level: NO ../ prefix!
# relocate @@HOMEBREW_PREFIX@@ (19 chars) -> $P (fits; real file is libSDL2-2.0.0.dylib)
install_name_tool -id "$P/opt/sdl2-compat/lib/libSDL2-2.0.0.dylib" \
  "$P/Cellar/sdl2-compat/2.32.76/lib/libSDL2-2.0.0.dylib"
install_name_tool -id "$P/opt/sdl3/lib/libSDL3.0.dylib" \
  "$P/Cellar/sdl3/3.4.22/lib/libSDL3.0.dylib"
sed -i '' "s|@@HOMEBREW_PREFIX@@|$P|g" "$P/Cellar/sdl2-compat/2.32.76/bin/sdl2-config"
codesign --force --sign - "$P/Cellar/sdl2-compat/2.32.76/lib/libSDL2-2.0.0.dylib" \
                         "$P/Cellar/sdl3/3.4.22/lib/libSDL3.0.dylib"
"$P/bin/sdl2-config" --cflags --libs    # expect -I$P/include/SDL2 … -L$P/lib -lSDL2
file "$P/lib/libSDL2-2.0.dylib"         # expect arm64
```

Why Cellar layout matters: mac_app's `sdl3_library()` resolves libSDL2's
`@loader_path/../../../../opt/sdl3/lib` rpath — only correct from
`Cellar/sdl2-compat/<v>/lib` (probed: resolves to `$P/Cellar/sdl3/<v>/lib`).

### Step 3 — wrapper compilers (the `-arch` injection point)

Smart wrapper: appends `-arch arm64` except for Windows-target compiles and
when `-arch` is already present (probe-verified harmless either way, but this
avoids warnings in the many `--target=*windows*` guest builds).

```sh
mkdir -p "$SCRATCH/crossbin"
for c in clang clang++; do
cat > "$SCRATCH/crossbin/$c" <<EOF
#!/bin/sh
for a in "\$@"; do
  case "\$a" in
    --target=*windows*|-arch) exec "/usr/local/opt/llvm/bin/$c" "\$@" ;;
  esac
done
exec "/usr/local/opt/llvm/bin/$c" -arch arm64 "\$@"
EOF
chmod +x "$SCRATCH/crossbin/$c"
done
"$SCRATCH/crossbin/clang" -arch arm64 --version  # Target: arm64-apple-darwin…
printf 'int main(){return 0;}\n' | "$SCRATCH/crossbin/clang" -x c - -o "$SCRATCH/t-arm" && file "$SCRATCH/t-arm"
```

Notes: `NEO98_LLVM_BIN=$SCRATCH/crossbin` makes `tool_environment()` put it
first (blocker 6) while `ld.lld`, `llvm-ar`, … fall through to
`/usr/local/opt/llvm/bin` in the same prepended PATH. Compiler-identity/cache
hashes include the wrapper + its `--version`, so no stale x86_64 objects can
be reused from this tree. Real compiler = Intel brew llvm (after Step 0);
`/usr/bin/clang` would also work as the wrapped target.

### Step 4 — patches to the writable copy

```sh
cd "$SRC"
python3 - <<'PY'
from pathlib import Path
# P1: FEX — processor/architecture override (FEX keys off CMAKE_SYSTEM_PROCESSOR)
p = Path("tools/build_fex_host.py"); t = p.read_text()
old = "'-DENABLE_LTO=OFF',"
assert t.count(old) == 1
p.write_text(t.replace(old, old + "\n            '-DCMAKE_SYSTEM_NAME=Darwin', '-DCMAKE_SYSTEM_PROCESSOR=arm64',\n"
                                  "            '-DCMAKE_OSX_ARCHITECTURES=arm64', '-DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY',"))
# P2: DOSBox Pure — hardcoded /usr/bin/clang++ needs explicit -arch (compile + link)
p = Path("tools/build_dosbox_pure.py"); t = p.read_text()
a = "'-fno-ident', '-ffunction-sections']"; assert t.count(a) == 1
t = t.replace(a, "'-fno-ident', '-ffunction-sections', '-arch', 'arm64']")
b = "'-dynamiclib', '-Wl,-exported_symbols_list,'"; assert t.count(b) == 1
t = t.replace(b, "'-dynamiclib', '-arch', 'arm64', '-Wl,-exported_symbols_list,'")
p.write_text(t)
# P3 (belt-and-braces): Unicorn — explicit compiler + never run test binaries
p = Path("tools/build_unicorn_host.py"); t = p.read_text()
a = "'-DUNICORN_BUILD_TESTS=OFF', '-DUNICORN_INSTALL=OFF',"; assert t.count(a) == 1
p.write_text(t.replace(a, a + "\n                   '-DCMAKE_C_COMPILER=clang', '-DCMAKE_CXX_COMPILER=clang++',\n"
                               "                   '-DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY',"))
print("patched")
PY
```

### Step 5 — environment (export once, build in same shell)

```sh
export PATH="/tmp/armbrew/bin:$SCRATCH/crossbin:/usr/local/bin:/usr/local/sbin:/usr/bin:/bin:/usr/sbin:/sbin"
export NEO98_LLVM_BIN="$SCRATCH/crossbin"     # wrapper wins in tool_environment()
export CC=clang CXX=clang++                  # Unicorn /usr/bin/cc trap
export ARCHFLAGS='-arch arm64'               # Unicorn CMake honors $ENV{ARCHFLAGS}
export CMAKE_OSX_ARCHITECTURES=arm64         # belt for env-inheriting cmakes
export MACOSX_DEPLOYMENT_TARGET=13.0         # matches bundle LSMinimumSystemVersion
export NEO98_DWARFDUMP=/usr/local/opt/llvm/bin/llvm-dwarfdump
export NEO98_NATIVE_JOBS=6 NEO98_FEX_JOBS=6 NEO98_DOSBOX_JOBS=6   # 9750H/64GB; defaults are 4
export NEO98_WITH_HOST_MEDIA=0               # default off anyway; Kodi media is a big extra
unset NEO98_CPU NEO98_WITH_FEX NEO98_RELEASE_VERSION NEO98_GPU NEO98_SIGN_IDENTITY
# python3 must resolve to x86_64 brew python (/usr/local/bin/python3) for the driver/venv:
python3 -c 'import platform; assert platform.machine()=="x86_64"'
```

Key env vars and where they're read: `NEO98_LLVM_BIN` neo98.py:324–325;
`NEO98_NATIVE_JOBS` native_build.py:239 + build_unicorn_host.py:834;
`NEO98_FEX_JOBS` build_fex_host.py:153; `NEO98_DOSBOX_JOBS`
build_dosbox_pure.py:2272; `NEO98_DWARFDUMP` state_layout.py:36;
`NEO98_WITH_FEX=0` skips FEX entirely (native_app.py:305) — shortcut §7;
`NEO98_SIGN_IDENTITY` defaults ad-hoc (mac_app.py:407); `SDL_AUDIODRIVER=dummy`
is set by tool_environment itself.

### Step 6 — stage the three source-built engines (optional but recommended)

Pre-building de-risks debugging and lets you verify arch per component; the
app build reuses the stamps and skips finished work.

```sh
cd "$SRC"
python3 tools/build_fex_host.py --jobs 6
python3 tools/build_unicorn_host.py
python3 tools/build_dosbox_pure.py --jobs 6
file build/unicorn-host/lib/libunicorn.2.dylib build/dosbox-pure-host/lib/libdosbox-pure.dylib  # expect arm64
mkdir -p "$SCRATCH/arx" && (cd "$SCRATCH/arx" && ar x "$SRC/build/fex-host/build/FEXCore/Source/libFEXCore.a" && file *.o | head -3)  # expect arm64
```

### Step 7 — build the app

```sh
cd "$SRC"
python3 neo98.py app        # NO --target/--gpu: darwin app path must stay auto (blocker 1)
# -> build/Neo98.app ; mac_app prints "<path>: N MB, revision …, libraries: …"
```

### Step 8 — verify on Intel (cannot run it here)

```sh
APP="$SRC/build/Neo98.app"
file "$SRC/build/native-app/neo98-host" "$APP/Contents/MacOS/Neo98" "$APP/Contents/Frameworks"/*
lipo -info "$APP/Contents/MacOS/Neo98"                       # expect arm64
otool -L "$APP/Contents/MacOS/Neo98" | grep -v '^/System\|^/usr/lib'   # expect only @rpath/…
codesign --verify --deep --strict "$APP" && echo SIGN-OK
du -sh "$APP"
```

Expect Frameworks: `libSDL2-2.0.0.dylib`, `libSDL3.dylib`,
`libunicorn.2.dylib`, `libdosbox-pure.dylib` (mac_app bundles these; anything
else fails its leftover check at mac_app.py:521–527). Running the app needs an
arm64 Mac — Rosetta does not translate arm64→x86. Carry the .app over.

## 7. Optional / skipped pieces

- **Skip FEX entirely (fastest proof):** `NEO98_WITH_FEX=0 python3 neo98.py app`
  — removes the slowest build; 32-bit guests fall back to Unicorn
  (native_app.py:339–341), 16-bit already uses Unicorn. Performance only.
- **`neo98.py build` instead of `app`:** patch blocker 1 in the copy, e.g.
  add `or 'macos-arm64' if sys.platform=='darwin' and machine=='x86_64'` to the
  `local` expression in host_build_options.py:25–26. Not needed for the app;
  the resulting host binary still can't run on Intel.
- **Setup toolkit (QEMU/mtools/cabextract/tesseract/python, release-only via
  make_release_assets.py:173–177):** skipped in v1. `neo98.py app` then only
  warns "ISO setup needs Homebrew tools" (mac_app.py:491). A real cross
  toolkit needs: QEMU meson cross-file (host `aarch64-apple-darwin`), arm64
  glib/pixman/tesseract+leptonica bottles or source builds (tesseract is
  *copied from PATH*, setup_toolkit.py:244 — must be arm64), and patching
  `check()` to verify by `file` instead of executing. The bundled Python is
  already the arm64 pin (:120). Estimate: half a day, mostly QEMU.
- **Notarization/Developer ID:** not on ad-hoc path; `NEO98_SIGN_IDENTITY`
  only. `make_release_assets.py` additionally runs `check_release_bundle` +
  `smoke_qemu` (executes arm64 QEMU) — unusable here; use plain `app`.

## 8. Fallback if bottles misbehave: SDL from source

Build SDL 2.30.12 (pinned in tools/build_sdl2.py:27–31, but that script asserts
Linux X11/Wayland features — replicate manually, not via the script):
cmake with wrapper clang, `-DCMAKE_OSX_ARCHITECTURES=arm64
-DCMAKE_INSTALL_PREFIX=$P -DSDL_SHARED=ON -DSDL_STATIC=OFF -DSDL_TEST=OFF`.
Real SDL2 has no SDL3 runtime dep; mac_app's `sdl3_library()` returns None
when `@loader_path/libSDL3.dylib` isn't in the lib (mac_app.py:227). Trade-off:
brew sdl2-compat is what upstream tests against.

## Sizing (estimates — full build not run, per task constraint)

Host: i7-9750H, 12 threads, 64 GB. Defaults cap jobs at 4; Step 5 raises to 6
(each `-O2 -g` TU peaks ~1–2 GB).

| Component | Work | CPU estimate |
|---|---|---|
| Runtime+host objects | 243 src TUs (native_app.sources) + ~20 host .mm/.cpp, `-O2 -g`, jobs=6 | 10–30 min |
| FEXCore (Release, libs only) | pinned FEX + fmt/xxhash/… , jobs=6 | 15–35 min (skip with NEO98_WITH_FEX=0) |
| Unicorn (i386 guest only) | trimmed QEMU-derived tree | 3–8 min |
| DOSBox Pure | 109 TUs, `-O2 -flto` bitcode | 4–10 min |
| arm64 guest SDK (musl-math + dx modules) | windows-target compiles | 2–5 min |
| SDL bottles / venv / packaging | fetch + otool/codesign | 2–4 min |
| **Total first build** | | **~35–90 min** (CI arm64 release job incl. toolkit+notarize fits 60 min timeout on GH runners) |

Disk (scratch peak ~6–12 GB; 1.8 TiB free): SRC 64 MB + third_party imports
~100 MB + downloads few hundred MB; build/fex-host ~1–2 GB; unicorn-host
~300 MB; dosbox-pure-host ~400 MB; native-app object cache (`-g` DWARF-heavy)
1–3 GB; build/sdk ~200 MB; analysis-venv ~250 MB; `/tmp/armbrew` ~15 MB;
final Neo98.app without toolkit likely 80–250 MB (mac_app prints it).

## Unverified steps (explicit)

- **U1 FEX full build** with `SYSTEM_PROCESSOR=arm64` override — may hit extra
  configure checks or a built host tool that gets executed (would fail
  `bad CPU type`). Mitigation if hit: grep the downloaded tree in
  `build/fex-host/source` for `add_executable`, force that target x86_64 or
  pre-generate its output. Tiny-project CMake analogue verified.
- **U2 Unicorn full build** — `ARCHFLAGS`→`OSX_ARCHITECTURES` set before
  `project()` confirmed by reading pinned source; compiler-id skip verified
  only on tiny analogue. P3 patch covers the failure mode.
- **U3 DOSBox LTO link** — bitcode objects + patched `-arch` link via
  `/usr/bin/clang++`; if the link-flag patch is missed, ld fails on mixed
  arch. Compile/link patch lines are exact-string asserted in Step 4.
- **U4 State layout** — brew x86 llvm-dwarfdump/dsymutil parsing arm64 DWARF.
  Expected fine; failure is non-fatal (app builds, no saved states).
- **U5 Full app link** — wrapper `-arch` through cached_runner, `-mllvm`
  STATE_FLAGS. on arm64 codegen, Hypervisor framework link on Intel ld64.
  All standard cross operations, but not run end-to-end here.
- **U6 Bundle sealing** — codesign of arm64 dylib verified; full
  `seal()` (hypervisor entitlements + verify) on Intel codesign unverified.
- **U7 SDL3 bottle layout** — inspected (placeholder id, system-only deps);
  only sdl2-compat relocation was exercised end-to-end.
- **U8 Formula drift** — bottle sha/version extracted from HEAD at build time;
  sequoia tags may roll to tahoe/golden_gate (both exist in current formulae).
- **U9 Setup toolkit** — not attempted (§7).
- **U10** All timings/disk figures are estimates.

## Negative results worth remembering

- `CCC_OVERRIDE_OPTIONS=-arch arm64` does **not** work with Apple clang 17.
- `brew fetch --bottle-tag=arm64_sequoia` on Intel brew fetches source, and
  `--os/--arch` 404s — GHCR blob download (Step 2) is the working method.
- Flat Amdora-style extraction (`/tmp/brew-arm/<formula>/<ver>/`, as for node)
  is *not* sufficient for SDL: libSDL2's sdl3 rpath needs Cellar depth.
- `python3 neo98.py build` will always fail on this host until blocker 1 is
  patched; `python3 neo98.py app` will not — use `app`.
