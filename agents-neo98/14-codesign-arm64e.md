# 14 — Neo98.app codesigning audit + arm64 vs arm64e (for tl)

Host: Intel x86_64, macOS 15.8.5 (24H350). Neo98 source: `/tmp/neo98` (read-only; no
`build/` tree, hence no built `Neo98.app` to inspect — signing conclusions are from
`neo98.py`/`tools/*.py` + CI, corroborated on the tl side by direct binary inspection).
Scratch experiments: `/tmp/neo98-a14/`.

## TL;DR

- **Neo98.app signing does not matter to tl at all** — tl's loader never reads
  `LC_CODE_SIGNATURE`, entitlements, or hardened-runtime flags of a guest. The only
  signing-adjacent property that could ever matter is a Mach-O *encoding* property:
  arm64e authenticated chained fixups / PAC pointers.
- **Neo98.app is plain `arm64`, not arm64e.** No `-arch arm64e`, `-target …arm64e…`,
  `-march`, or ptrauth flag exists anywhere in its macOS build. So even that one
  exception does not bite: Neo98-as-guest would present unauthenticated fixups
  (formats 2/6) of the kind tl already applies, not auth formats 1/9/12.
- **tl itself is completely unsigned** (not even ad-hoc): no signature, no
  entitlements, no hardened runtime. Its host `dlopen`s (libSystem/libobjc/
  CoreFoundation/AppKit) are all Apple platform code and would pass library
  validation anyway — verified experimentally by signing a scratch copy of tl
  with `--options runtime` (see §3).

## 1. How Neo98.app is signed (`/tmp/neo98/tools/mac_app.py`, `native_app.py`)

Entry chain: `neo98.py app|dmg` → `tools/mac_app.py:main` → `build_app()`/`build_dmg()`
(mac_app.py:552-558 dispatch in neo98.py). Identity selection is central:

```python
def signing_identity():   # mac_app.py:403-407
    return os.environ.get('NEO98_SIGN_IDENTITY') or '-'
```

i.e. **ad-hoc (`-`) by default**; a Developer ID Application identity only when CI
imports one (`.github/workflows/release.yml`, macos job: keychain import from
secrets, `NEO98_SIGN_IDENTITY=$(security find-identity … Developer ID Application)`,
step guarded on all cert/notary secrets being present). The mac_app module docstring
says it outright: *"The signature is ad hoc; nothing is notarised"* (for the local path).

### Per-component signing in a local (ad-hoc) vs release (Developer ID) build

| Component | Signing call | Ad-hoc local | Developer ID release |
|---|---|---|---|
| `Contents/MacOS/Neo98` (main) | `seal(app)` mac_app.py:423-438: `codesign --force --sign <id> [*opts] --entitlements tools/arm64_hypervisor.entitlements <app>`, then `--verify --deep --strict` | opts = `[]` → **no hardened runtime** | opts = `--options runtime --timestamp` |
| `Contents/MacOS/neo98-dock-helper` | mac_app.py:479-480, no entitlements file | plain ad-hoc | `--options runtime --timestamp` |
| `Contents/Frameworks/*.dylib` (SDL2, SDL3, libunicorn.2, libdosbox-pure) | mac_app.py:508, after `install_name_tool` rewrites + `strip` | plain ad-hoc | `--options runtime --timestamp` |
| Toolkit Mach-Os under `Resources/toolkit/` (excl. qemu) | mac_app.py:516 | plain ad-hoc | `--options runtime --timestamp` |
| `…/toolkit/bin/qemu-system-i386` | `sign_qemu()` mac_app.py:410-420 — **always** `--options runtime --entitlements tools/qemu.entitlements` (only `+--timestamp` is conditional); verifies `allow-jit is True` afterwards | **hardened runtime even ad-hoc** | hardened runtime + timestamp (test: `tools/test_release_bundle.py:test_qemu_signature_requires_allow_jit`) |
| `Neo98.dmg` | `make_release_assets.py:220` (only when notarizing): `codesign --force --sign <id> --timestamp` | unsigned DMG | signed; app+dmg notarized/stapled via `xcrun notarytool` (`make_release_assets.py:notarize`, CI step) |

Order matters and is deliberate: `install_name_tool -id @rpath/…` (unicorn/mac_app
`fix_install_names`) invalidates signatures, so libraries are signed *after* name
rewrites, and the bundle is sealed last around the already-signed pieces.

Non-app paths:

- **Dev runners** (`build/native-app/neo98-host`, all `build_test` runners):
  `native_app.sign_for_hypervisor()` (native_app.py:203-212) — `codesign --force
  --sign - --entitlements tools/arm64_hypervisor.entitlements`, **no runtime flag**.
  Applied in `link_runner`/`cached_runner` (native_app.py:120,171).
- **Standalone unicorn lib** (`tools/build_unicorn_host.py:842`): plain ad-hoc after
  `install_name_tool -id`; re-signed properly when bundled into the app.
- **Standalone setup toolkit** (`tools/setup_toolkit.py:221-223`): plain ad-hoc for
  all binaries except qemu (→ `sign_qemu`, runtime+allow-jit); re-signed in-app.
- **Runtime-generated dock bundles**: Neo98 hand-writes an ad-hoc CodeSignature
  sealing Info.plist/CodeResources itself (`tools/host_dock_seal.h:Sign()`), because
  a user's Mac may lack Xcode's `codesign_allocate`. Self-contained, irrelevant to tl.

Self-update is the one place Neo98 *checks* signatures: `tools/update_app.py:270-295`
extracts `TeamIdentifier` and accepts a replacement app only if
`codesign --verify --deep --strict -R=<same-team Developer ID requirement>` passes;
ad-hoc copies are refused ("not signed for updates"). Not a tl concern.

### Entitlements actually requested

`tools/arm64_hypervisor.entitlements` (main app executable + dev runners):

```xml
com.apple.security.cs.allow-jit                        true
com.apple.security.cs.allow-unsigned-executable-memory true
com.apple.security.cs.disable-library-validation       true
com.apple.security.hypervisor                          true
com.apple.security.device.camera                       true
com.apple.security.device.audio-input                  true
```

`seal()`'s docstring explains the non-obvious ones: the hypervisor entitlement is
required or `hv_vm_create` refuses (ARM64 *Windows* programs run in a
Hypervisor.framework VM, `tools/host_arm64_cpu.cpp`); camera/mic entitlements are
required under a release's hardened runtime or capture silently returns nothing.

`tools/qemu.entitlements` (bundled qemu-system-i386 only): `allow-jit true` alone
(TCG JIT, including in ad-hoc builds).

**Absent everywhere** (grep over `/tmp/neo98/tools`, `src`, `.github`): 
`com.apple.security.cs.get-task-allow` (0 hits — no debuggability entitlement),
`com.apple.security.app-sandbox` (0 hits — the app is deliberately unsandboxed).
So of the four keys the task asked about: allow-jit ✓, allow-unsigned-executable-memory ✓,
disable-library-validation ✓ — all three on the main executable; get-task-allow ✗.

### Hardened runtime & library validation in Neo98

- Ad-hoc local app: **no hardened runtime** on main/helper/frameworks (only bundled
  qemu), hence no library validation either. Entitlements are still attached (they
  cost nothing and the hypervisor one is needed).
- Developer ID release: **hardened runtime everywhere**, but the main executable's
  `disable-library-validation` entitlement waives library validation for the whole
  Neo98 process — which is load-bearing (next paragraph).

### Does Neo98 itself dlopen anything? (validation-relevant)

Production macOS dlopens in the entire tree: exactly one.

```cpp
// tools/host_dos_vm.cpp:188 (copy made at :172-184 from TMPDIR + pid + slot)
core.handle = dlopen(copy, RTLD_NOW | RTLD_LOCAL);
```

The DOSBox-Pure core (`libdosbox-pure.dylib`, bundled in Frameworks) is *copied* to
`$TMPDIR/neo98-dos-core-<pid>-<slot>.dylib`, dlopened, and unlinked. The copy keeps
the Mach-O's own signature bytes, and there is **no explicit validation code anywhere**
(grep `SecCode|CS_CHECK|csops|kSecCode` in `src/`+`tools/`: 0 real hits). It relies
on dyld + entitlements: same-team signature passes validation anyway, and
`disable-library-validation` covers the out-of-bundle path. Everything else
(SDL2/SDL3/Unicorn) is a normal `@rpath` dependency dyld loads at process start
(mac_app.py:457 comment: *"The DOS machine is opened with dlopen, so otool does not
name it"*). The only other dlopen (`tools/vulkan_program.cpp:60`, libshaderc) is the
Linux build path (`NEO98_WITH_VULKAN`/Linux x86_64 only).

Note for tl: this is Neo98's *host* behaviour when running natively. As a tl guest,
Neo98's Windows-ARM64 guest DLLs and its Hypervisor VM are PE/HV concepts, not Mach-O
dylibs — but the Mach-O side (Frameworks dylibs are linked host libraries) is exactly
what tl's loader handles generically (§3).

## 2. Neo98.app arch flavour: plain arm64, not arm64e

Evidence (all negative greps are over `tools/`, `src/`, `sdk/`, `.github/`,
`neo98.py`, `CMakeLists.txt`; patterns `arm64e|ptrauth|pointer-auth|BRAA|-march=arm|target-cpu|CMAKE_OSX_ARCHITECTURES|aarch64-apple|arm64-apple`):

- CI: `runs-on: macos-15`, step `test "$(uname -m)" = arm64` (release.yml macos job).
  No `-arch` flag anywhere in the macOS build; `neo98.py:tool_environment()` only
  prepends Homebrew llvm/lld to PATH.
- Host compile flags (native_app.py:25,455): `FLAGS = [-std=c++17 -O1 -g
  -fsanitize=address,undefined -Werror=implicit-fallthrough]` (test builds),
  `FAST_FLAGS = [-std=c++17 -O2 -g -Werror=implicit-fallthrough]` (release host),
  plus x86_64-Linux-only additions. No arch/target/march/cpu flags at all →
  clang++ default triple of the arm64 runner = `arm64-apple-darwin`,
  `cpusubtype = CPU_SUBTYPE_ARM64_ALL (0)`, caps `0x00`. (arm64e requires an
  explicit `-arch arm64e`/`-target arm64-apple-…` with the `e`, minting
  subtype `2 | 0x80000000 PTRAUTH_ABI` — tl's `src/macho.h:90`.)
- Bundled libs follow suit: Unicorn `CMAKE_ARGUMENTS` (build_unicorn_host.py:37) =
  `Release, UNICORN_ARCH=x86` (guest CPU, not host arch!), no
  `CMAKE_OSX_ARCHITECTURES`; DOSBox Pure `FLAGS` (build_dosbox_pure.py:79) with the
  comment at :70 *"‑mcpu=apple-m1 is the default of the arm64 macOS target already"*.
- Root `CMakeLists.txt` is Linux-x86_64-only (`FATAL_ERROR … The macOS build uses
  neo98.py`) — no macOS arch info there.
- Every other "arm64" in the tree is the **Windows guest** side, not Mach-O:
  `tools/arm64_sdk.py:685,701,1062` (`--target=aarch64-pc-windows-msvc /
  aarch64-w64-windows-gnu`, `lld-link /machine:arm64`, `CMAKE_SYSTEM_PROCESSOR ARM64`)
  builds PE/COFF ARM64 programs for the Hypervisor VM — Mach-O subtypes and PAC
  fixups do not exist there. Neo98's own unwinder even bakes the assumption in:
  `src/arm64_unwind.cpp:183` — `pac_sign_lr: a program here runs without pointer
  authentication`.
- The single explicit Mach-O arm64 target in the tree is a test fixture using plain
  arm64 again: `tools/test_state_frames_inputs.py:58,69`
  (`--target=arm64-apple-macos13`, `ld64.lld -arch arm64`).
- Packaging name confirms thin single-arch: `write_release(resources, 'macos-arm64')`
  (mac_app.py, in `build_app`); update feed `PACKAGES = {'macos-arm64': 'Neo98.dmg', …}`.

Corroboration from tl's own tree: MiniApp is built `-target arm64-apple-macosx13.0`
(`Makefile.am:34`) and `otool -hv` shows `ARM64 ALL caps 0x00`; `tl-info` reports
`arch: arm64 (cputype 0x100000c subtype 0)` with chained fixups. That is the exact
shape a Neo98.app binary would have.

**Consequence for tl:** a Neo98.app guest slice would be plain arm64. Whatever
chained fixups its linker emits are the unauthenticated DYLD_CHAINED_PTR_64 formats
(2/6), which tl's `apply_chained` handles. The known tl gap — arm64e authenticated
(Known failure: TextEdit/Launchpad arm64e slices die at the first `braa` in
`__auth_stubs`, `agents-app/35-system-app-test.md`; README: *"arm64e authenticated
pointers (PAC is stripped/no-oped in strip mode)"*) — is driven by the *slice subtype*
(base 2 + PTRAUTH_ABI) and auth-bit chained entries, not by the codesign blob.
Neo98 triggers neither. (tl does partially strip auth where it can: loader.c:209-221
reads formats 1/9/12 auth binds as plain `image_actual+tgt`, discarding
diversity/key; interp.c:156+ strips PAC on BRAA/BLRAA/RETAA — but that path is
irrelevant for a plain-arm64 Neo98.)

Caveat: no built `Neo98.app` exists in `/tmp/neo98/build` on this Intel host, so
`codesign -dvvv`/`otool -hv` on the real binary was impossible; the conclusion rests
on the build scripts + CI above, which leave no way to produce an arm64e slice.

## 3. tl's own signature/entitlements, and hardened-runtime risk to its dlopens

Direct inspection of `/Users/lucy/Documents/Default Project/TranslationLayer/tl`
(and identical copies `tl-run`, `tl-info`, `tl-list-imports`, 111376 bytes each):

```
$ file tl
Mach-O 64-bit executable x86_64
$ codesign -dvvv tl ; codesign -d --entitlements - --xml tl ; codesign --verify tl
tl: code object is not signed at all        (all three; exit 1)
$ otool -hv tl
MH_MAGIC_64  X86_64  ALL  caps 0x00  EXECUTE  NOUNDEFS DYLDLINK TWOLEVEL PIE MH_HAS_TLV_DESCRIPTORS
$ otool -L tl
/usr/lib/libSystem.B.dylib  (only dependency)
```

`Makefile.am:1` is just `AM_CFLAGS = -O2 -g … -arch x86_64 -isysroot $(SDK)`; there is
**no codesign step for tl itself** (the only codesign in the Makefile is for the
MiniApp *guest* bundle: `codesign --force --sign - build/MiniApp.app || true`,
Makefile.am:36). So: no CS flags, no CS_RUNTIME, no entitlements — library validation
and JIT restrictions simply do not apply to the tl process today. (Unsigned x86_64
runs fine on Intel macOS; it would not be acceptable if tl were ever built arm64.)

tl's host-side dynamic loading (`src/hostcall.c`, `src/loader.c`):

- `resolve_symbol`: `dlopen("/usr/lib/libSystem.B.dylib", RTLD_NOW|RTLD_GLOBAL)` (:76),
  fallback `dlopen(g_libs[i], …)` for each guest `LC_LOAD_DYLIB` name (:95), then
  `dlsym(RTLD_DEFAULT, …)`.
- `objc_rt_init`: `dlopen("/usr/lib/libobjc.A.dylib", …)` (:219) and
  `dlopen("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", …)` (:225);
  AppKit etc. arrive transitively through guest-named framework paths in `g_libs`.
- Loader classification (`loader.c:452`, `is_system_libname`): `/usr/lib/libSystem`,
  `/usr/lib/libobjc`, `/System/Library/Frameworks/…`, `libc++`, `libgcc` are treated
  as *host* libraries (dlopen path above); every other `LC_LOAD_DYLIB` entry is
  **guest-loaded by tl's own loader** (`find_guest_lib`/`load_guest_deps`/
  `dep_phase1`: file read, segments mmap'd into the region registry, exports trie
  registered) — dyld never sees guest arm64 code, and guest fetch is software-checked
  against the region registry, never native execution.

Guest signature handling: **none.** `grep LC_CODE_SIGNATURE|codesign|CS_` over
`src/loader.c`+`src/main.c` = 0 hits (the header-only `src/macho.h` parser records
the command, the runtime loader doesn't use it). tl reads only: fat slice choice
(first/preferred arm64 slice), segments, entry, chained fixups, bind/rebase streams,
exports trie, `LC_LOAD_DYLIB` names, and `CFBundleExecutable` for `.app` bundles.

### Scratch experiment: would hardened runtime break tl's dlopens?

Copied tl to `/tmp/neo98-a14/tl-run`, signed it hardened adhoc with **zero
entitlements**:

```
codesign --force --sign - --options runtime /tmp/neo98-a14/tl-run
CodeDirectory … flags=0x10002(adhoc,runtime) … Runtime Version=15.5.0
codesign -d --entitlements - --xml  →  (empty)
```

Results: `hello.arm64` guest prints `Hello from arm64!` (exit 0); `MiniApp.app`
(AppKit via host dlopens) stayed in its GUI event loop for the full 8 s observation
window (killed by the harness, no output, no validation error) — exactly the
behaviour of the unsigned tl. This is expected: library validation permits
Apple-platform-signed (and same-team) code, and every library tl dlopens on the
host-system path is platform-signed x86_64.

Residual theoretical risk, only if tl were hardened *and* a guest named a third-party
host dylib in `LC_LOAD_DYLIB`: the `resolve_symbol` fallback `dlopen(g_libs[i])`
would be rejected for non-Apple/non-same-team code. In practice those libraries are
guest-loaded by tl's own loader and symbols hit `guest_sym_lookup` first
(hostcall.c, before the dlopen fallback), so this is a fallback-of-a-fallback.
If tl ever ships Developer-ID+runtime, the cheap insurance is one entitlement —
`com.apple.security.cs.disable-library-validation` (the same one Neo98 carries) —
plus `allow-jit`/`allow-unsigned-executable-memory` only if a native JIT ever
replaces the interpreter. Today, unsigned/ad-hoc needs neither.

## 4. Conclusion: what Neo98.app signing properties matter for tl?

**None.** tl ignores the guest's CodeSignature, entitlements, hardened-runtime flag,
team ID, and notarization entirely; it interprets the guest Mach-O in-process, so
Neo98's `allow-jit`/`allow-unsigned-executable-memory`/`disable-library-validation`/
`hypervisor`/camera/mic entitlements neither help nor hinder (they grant privileges
to *dyld/the kernel on behalf of the native process*, and tl is not that process —
e.g. Neo98's `hv_vm_create` would fail under tl for lack of a usable
Hypervisor.framework host call on x86_64, not for lack of an entitlement).

The single signing-adjacent exception in principle — arm64e authenticated fixups/PAC,
which are an ABI property stamped into the slice subtype and chained-fixup stream by
the linker, not something codesign adds — does not apply: Neo98.app is plain arm64
(subtype 0, no PTRAUTH_ABI), built by bare clang++ on an arm64 GitHub runner with no
arch-override flags anywhere. Fed to tl, Neo98.app would look exactly like MiniApp
shape-wise (plain arm64 + unauthenticated chained fixups), and tl's remaining
Neo98-specific obstacles would be functional (SDL/Unicorn/Hypervisor host calls,
GUI/JIT assumptions), not cryptographic.
