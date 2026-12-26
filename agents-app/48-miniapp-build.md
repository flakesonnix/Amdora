# 48 — MiniApp Build: Reproducible Minimal arm64 `.app`

> **Agent 48/50 · `agents-app/` series.** Scope: the smallest useful
> `.app` this repo can build today — a standard macOS app bundle
> (`Contents/Info.plist` + `Contents/MacOS/<exe>`) around a plain-arm64
> console executable, produced by one shell script with pinned flags and
> ad-hoc signing. Source layout: `apps/MiniApp/` (relative to
> `TranslationLayer/`). The script generalises to more apps (§9).
>
> **Honest scope:** this is *not* a GUI app and creates no AppKit
> window. The executable is a C `main()` using `write(2)` only — no
> AppKit/Foundation/libobjc — so it (a) runs natively on Apple Silicon
> and (b) runs on the Intel dev host through `tl-run`, exactly like the
> `tests-src/` guests. Real GUI bundles stay out of v1 Translator scope
> (`README.md` "What works / what doesn't", `agents/17-frameworks-gui.md`
> §1.2: `.app`/`Info.plist`-driven GUI launches are rejected). What this
> recipe *does* give the project is a valid, signed, reproducible
> bundle fixture with the right shape for a future GUI spike to grow
> into, and a second way (besides bare `testdata/*.arm64`) to feed the
> loader an arm64 Mach-O that lives inside a bundle.

## 0. Verified environment (2026-12-26, this machine)

Every command in §2–§8 was exercised verbatim in a scratch copy of the
`apps/MiniApp/` tree before being written here.

| Fact | Value |
|---|---|
| Host | Intel (`uname -m` → `x86_64`), macOS 15.8.5 (24H350) |
| Compiler | Apple clang 17.0.0 (clang-1700.0.13.5), Command Line Tools only |
| SDK | `xcrun --sdk macosx --show-sdk-path` → `…/MacOSX15.5.sdk` |
| Translator | `TranslationLayer/tl-run`, `tl-info`, `tl-list-imports` (repo root) |
| Result | `file` → `Mach-O 64-bit executable arm64`; `tl-run` → `Hello from MiniApp (arm64 in .app)`, exit 0; two consecutive builds byte-identical per file (§7) |

Paths in the transcripts below are shortened to the repo-relative form;
the build itself embeds no absolute paths (`-g0`, §5).

## 1. Source layout

```
TranslationLayer/
└── apps/
    └── MiniApp/
        ├── build.sh            # §4 — the whole recipe; chmod +x
        ├── Info.plist.in       # §3 — plist template (__APP_NAME__ …)
        ├── src/
        │   └── main.c          # §2 — the entire guest program
        └── build/              # GENERATED, gitignored (add to .gitignore)
            └── MiniApp.app/
                └── Contents/
                    ├── Info.plist                  # rendered by build.sh
                    ├── MacOS/MiniApp               # arm64 executable
                    ├── Resources/                  # empty placeholder
                    └── _CodeSignature/CodeResources  # written by codesign
```

Rules:

- Nothing outside `apps/MiniApp/build/` is written by the build.
  `build/` must be gitignored (`apps/MiniApp/build/` in
  `TranslationLayer/.gitignore`); the `.app` is a build artefact, never
  committed and never hand-edited (any edit breaks the signature seal,
  §6).
- No `PkgInfo` (legacy `APPL????` file — modern LaunchServices does not
  need it), no `Frameworks/`, no nibs/icons/asset catalogs. Add
  `Contents/Resources/` content only when a program actually reads it;
  `codesign` seals whatever is present at sign time.
- One app per directory for real apps. The script's `[AppName]`
  argument + `APP_ID=` override (§9) exist for demos/second fixtures,
  not as a substitute for a per-app `src/main.c` + bundle id.

## 2. `apps/MiniApp/src/main.c`

Deliberately the import surface of `tests-src/hello.c`: one libSystem
call (`write`), hand-declared, no stdio, no heap, no argument parsing.
That is what lets the *same* binary run under `tl` on Intel and
natively on Apple Silicon with zero framework shims.

```c
/* MiniApp: minimal arm64 console program packaged inside a .app bundle.
 * No AppKit/Foundation/libobjc: write(2) only, so TranslationLayer's
 * libSystem surface (see agents/08) suffices on an Intel host, and the
 * same binary runs natively on Apple Silicon. stdout is discarded when
 * launched via Finder/open(1) -- run Contents/MacOS/MiniApp directly
 * (natively or via tl-run) to see the output. */
extern long write(int fd, const void *buf, unsigned long len);

static void write_all(const char *s, unsigned long len)
{
    while (len > 0) {
        long n = write(1, s, len);
        if (n <= 0)
            return;
        s += (long)n;
        len -= (unsigned long)n;
    }
}

int main(void)
{
    static const char msg[] = "Hello from MiniApp (arm64 in .app)\n";
    write_all(msg, sizeof(msg) - 1);
    return 0;
}
```

## 3. `apps/MiniApp/Info.plist.in`

Template rendered by `build.sh` (§4, step 3) into
`MiniApp.app/Contents/Info.plist`. Placeholders: `__APP_NAME__`,
`__BUNDLE_ID__`, `__VERSION__`, `__BUILD_NUM__`, `__MINOS__`.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>__APP_NAME__</string>
	<key>CFBundleExecutable</key>
	<string>__APP_NAME__</string>
	<key>CFBundleIdentifier</key>
	<string>__BUNDLE_ID__</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>__APP_NAME__</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>__VERSION__</string>
	<key>CFBundleVersion</key>
	<string>__BUILD_NUM__</string>
	<key>LSMinimumSystemVersion</key>
	<string>__MINOS__</string>
	<key>LSUIElement</key>
	<true/>
</dict>
</plist>
```

Key notes:

| Key | Why it is (not) here |
|---|---|
| `CFBundleExecutable` | Must byte-match `Contents/MacOS/<name>`; LaunchServices refuses the launch otherwise. This is the one key a typo silently breaks. |
| `CFBundleIdentifier` | Reverse-DNS placeholder `com.example.translationlayer.miniapp`. Change for anything distributed; LaunchServices/TCC key on it. |
| `CFBundlePackageType` = `APPL` | Marks the bundle as an application. |
| `LSMinimumSystemVersion` | Rendered from the same `MINOS` as the clang target (§5) so plist and `LC_BUILD_VERSION` never disagree. Default `13.0` — load-bearing, see §5. |
| `LSUIElement` = `true` | Console fixture: no Dock icon, terminates when `main` returns. Remove for a future real GUI app (which would also need `NSPrincipalClass` + AppKit — out of scope here). |
| *(absent)* `NSPrincipalClass`, `CFBundleDocumentTypes`, icon keys, `NS*UsageDescription` | No AppKit bootstrap, no document types, no icon, no TCC-gated APIs used. Absence is intentional, not an oversight. |
| *(absent)* entitlements file | No sandbox/Hardened-Runtime entitlements for a local fixture; signing is ad-hoc (§6). Do not invent `com.apple.security.*` keys the program does not need. |

## 4. `apps/MiniApp/build.sh`

```sh
#!/bin/sh
# build.sh -- reproducible minimal arm64 .app for TranslationLayer fixtures.
# Usage: ./build.sh [AppName]        (default: MiniApp)
# Env overrides: CC SDKROOT MINOS APP_ID VERSION BUILD OPT DEBUG
#                SOURCE_DATE_EPOCH SIGN_IDENTITY SIGN_FLAGS
set -eu

APP_NAME="${1:-MiniApp}"
BUNDLE_ID="${APP_ID:-com.example.translationlayer.miniapp}"
MINOS="${MINOS:-13.0}"
VERSION="${VERSION:-1.0.0}"
BUILD_NUM="${BUILD:-1}"
OPT="${OPT:--O2}"
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-0}"
SIGN_IDENTITY="${SIGN_IDENTITY:--}"
SIGN_FLAGS="${SIGN_FLAGS:-}"

CC="${CC:-clang}"
SDKROOT="${SDKROOT:-$(xcrun --sdk macosx --show-sdk-path)}"

SRC_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
SRC="$SRC_DIR/src/main.c"
PLIST_SRC="$SRC_DIR/Info.plist.in"
OUT_DIR="$SRC_DIR/build"
APP="$OUT_DIR/$APP_NAME.app"
EXE_DIR="$APP/Contents/MacOS"
EXE="$EXE_DIR/$APP_NAME"

case "$APP_NAME" in
''|*[!A-Za-z0-9_-]*)
    echo "build.sh: bad app name: $APP_NAME" >&2; exit 2 ;;
esac
[ -f "$SRC" ] || { echo "build.sh: missing $SRC" >&2; exit 1; }
[ -f "$PLIST_SRC" ] || { echo "build.sh: missing $PLIST_SRC" >&2; exit 1; }

if [ "${DEBUG:-0}" = "1" ]; then DEBUG_FLAGS="-O0 -g"; else DEBUG_FLAGS="$OPT -g0"; fi

# 1. Assemble an empty bundle skeleton; compile straight into it.
rm -rf "$APP"
mkdir -p "$EXE_DIR" "$APP/Contents/Resources"

# 2. Compile the plain-arm64 executable (never arm64e: agents/18-build-system.md).
#    -fno-builtin/-fno-stack-protector mirror the Makefile guest flags and keep
#    the import surface to libSystem write/exit for tl-run; drop them for a
#    native-only Apple Silicon build if desired. MINOS>=12 is load-bearing:
#    11.0 binaries use classic lazy binding (__stub_helper -> dyld_stub_binder)
#    which current tl cannot resolve (exit 139); >=12 uses chained fixups.
# shellcheck disable=SC2086
"$CC" -target "arm64-apple-macosx$MINOS" \
    -isysroot "$SDKROOT" \
    -std=c11 $DEBUG_FLAGS \
    -Wall -Wextra -Werror \
    -fno-builtin -fno-stack-protector \
    -Wl,-dead_strip \
    -o "$EXE" "$SRC"
chmod 755 "$EXE"

# 3. Render + validate Info.plist.
sed -e "s/__APP_NAME__/$APP_NAME/g" \
    -e "s/__BUNDLE_ID__/$BUNDLE_ID/g" \
    -e "s/__VERSION__/$VERSION/g" \
    -e "s/__BUILD_NUM__/$BUILD_NUM/g" \
    -e "s/__MINOS__/$MINOS/g" \
    "$PLIST_SRC" > "$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist" >/dev/null

# 4. Normalise timestamps (SOURCE_DATE_EPOCH, default 0 = 1970-01-01 UTC).
STAMP="$(TZ=UTC date -r "$SOURCE_DATE_EPOCH" +%Y%m%d%H%M.%S)"
find "$APP" -exec touch -t "$STAMP" {} +

# 5. Ad-hoc sign the assembled bundle. --timestamp=none avoids a network
#    timestamp and keeps output deterministic. No --deep (no nested code),
#    no entitlements, no --options runtime for this local fixture.
# shellcheck disable=SC2086
codesign --force --sign "$SIGN_IDENTITY" --timestamp=none $SIGN_FLAGS "$APP"
codesign --verify --strict "$APP"
# Signing rewrites _CodeSignature/; re-stamp, then verify once more (mtime is
# not covered by the signature, so this must still pass).
find "$APP" -exec touch -t "$STAMP" {} +
codesign --verify --strict "$APP"

echo "built: $APP"
file "$EXE"
lipo -info "$EXE"
codesign -dv "$APP" 2>&1 | grep -E 'Identifier|Format|CodeDirectory' || true
```

Bundle assembly, in order (the order is the recipe):

1. **Skeleton:** `rm -rf` any previous `<App>.app` (idempotent rebuilds),
   `mkdir -p Contents/MacOS Contents/Resources`.
2. **Compile directly into** `Contents/MacOS/<AppName>` — no staging file,
   no `lipo` (single-arch by design, §5).
3. **Render** `Info.plist` by `sed` substitution (values contain no `/` or
   `&`, the two `sed` replacement hazards, by construction) and
   `plutil -lint` it. A leftover `__PLACEHOLDER__` still lints as a valid
   string, so §8's acceptance check greps for `__` too.
4. **Stamp** every file/directory to `SOURCE_DATE_EPOCH` (default 0,
   `TZ=UTC` so the epoch→timestamp conversion is machine-independent).
5. **Sign last**, after all bundle content is final (§6), verify, re-stamp
   (signing rewrites `_CodeSignature/CodeResources` with fresh mtimes),
   verify again.

## 5. Clang flags — and the one that is load-bearing

| Flag | Why |
|---|---|
| `-target arm64-apple-macosx$MINOS` (default `13.0`) | Plain `arm64`, never `arm64e` (PAC is a different ABI; `agents/18` §1). `MINOS` also feeds `LSMinimumSystemVersion`. |
| `-isysroot "$SDKROOT"` | `SDKROOT` env wins if set (pinned build), else `xcrun --sdk macosx`. Record which SDK you used: it stamps `LC_BUILD_VERSION sdk`, so changing SDKs changes output bytes (§7). |
| `-std=c11 … -Wall -Wextra -Werror` | Same hygiene bar as the repo `Makefile`. |
| `-O2 -g0` (default) / `-O0 -g` (`DEBUG=1`) | `-g0` is the reproducibility choice: no DWARF, hence no build-path embedding (verified: `strings <exe> \| grep <build-dir>` is empty). Debug builds trade that away knowingly. |
| `-fno-builtin -fno-stack-protector` | Mirrors the `Makefile` guest flags. Consequence: import surface stays at libSystem `_write` (plus crt1/`exit` machinery), which `tl` services. For a *native-only* Apple Silicon build these may be dropped — but then re-verify under `tl` before claiming translation support; stack-protector adds `__stack_chk_fail` imports. |
| `-Wl,-dead_strip` | Drops unreferenced sections; keeps the fixture minimal. Verified harmless under `tl`. |
| *(absent)* `-arch` | Redundant with `-target`; `-target` is the `Makefile` idiom. |
| *(absent)* `-nostdlib`, `-framework …` | This is a normal dyld/`LC_MAIN` executable (like a real app's), routed through `tl`'s loader — the `-nostdlib` `_start`+raw-syscall variant in `tests-src/` is a separate fixture, not an app recipe. No frameworks: see scope note at top. |
| *(absent)* `-march=native`, `-mmacosx-version-min=10.15` | Native tuning would make the guest non-baseline; the 10.15 floor silently becomes `minos 11.0` for arm64 and hits the failure below. |

### ⚠ `MINOS=11.0` builds crash `tl-run`; `13.0` is the default for a reason

Verified on this machine with the §2 source, varying only the target:

| `-target …macosx…` | `tl-run` result | Mach-O shape |
|---|---|---|
| `11.0` | **exit 139**, stderr `tl-run: unresolved import  -> stub returning 0` (`TL_TRACE_IMPORTS=1`), no stdout | Classic binding: `LC_DYLD_INFO_ONLY`, `__TEXT/__stub_helper` + `__DATA/__la_symbol_ptr` → `dyld_stub_binder` |
| `12.0`, `13.0`, `13.5`, `14.0` | `Hello from MiniApp (arm64 in .app)`, exit 0 | `LC_DYLD_CHAINED_FIXUPS` (+ exports trie), direct stubs |

Current `tl` implements the chained-fixup path (repo `Makefile` guests
and the `README` example both target `13.0` for this reason); the
classic lazy-bind path through `dyld_stub_binder` is not resolved and
the guest dies. So: **keep the `13.0` default**. The trade-off is real
and stated: `LSMinimumSystemVersion 13.0` also means the bundle will
not launch natively on macOS 11/12. If a macOS-11-native variant is
ever wanted, build it as a separate, explicitly *not* `tl`-runnable
artefact — do not lower the default and break the fixture.

## 6. Codesigning (ad-hoc)

```sh
codesign --force --sign - --timestamp=none "$APP"   # what build.sh step 5 runs
codesign --verify --strict --verbose=4 "$APP"
codesign -dv "$APP"
```

Expected verification output:

```
MiniApp.app: valid on disk
MiniApp.app: satisfies its Designated Requirement
Identifier=com.example.translationlayer.miniapp
Format=app bundle with Mach-O thin (arm64)
CodeDirectory v=20400 size=509 flags=0x2(adhoc) hashes=9+3 location=embedded
TeamIdentifier=not set
```

Rules and rationale:

- **Sign the assembled bundle, once, last.** The linker already
  ad-hoc-signs the arm64 slice (`flags=0x20002(adhoc,linker-signed)` on
  a bare binary, `agents/18` §2), but only the bundle-level sign seals
  `Contents/Info.plist` etc. into `_CodeSignature/CodeResources`.
  Reordering (sign, then edit the bundle) invalidates the seal.
- **`--sign -`** = ad-hoc identity: no certificate, no Team ID, no
  keychain. Correct for a local fixture. `SIGN_IDENTITY=<name>` /
  `SIGN_FLAGS=…` env overrides exist for experiments only;
  Developer-ID + Hardened Runtime + notarization is a distribution
  project (`agents/14-signing-sandbox.md` §12), not this recipe.
- **`--timestamp=none`**: skips the RFC 3161 network timestamp —
  deterministic output and no network dependency in the build.
- **No `--deep`**: there is no nested code to sign. If helpers/frameworks
  are ever added, sign them inside-out individually; `--deep` over
  guest content is explicitly called out as a trap in `agents/14` §7.1.
- **No `--options runtime`, no entitlements file**: Hardened Runtime /
  library-validation expectations and sandbox entitlements are
  meaningful only with a real distribution identity. (Note `tl` never
  evaluates the guest signature anyway — `agents/14` §1: guest signing
  is provenance metadata here, not a kernel gate.)
- **Re-stamping after signing is safe** (verified): signatures cover
  file *contents*, not mtimes, so the script's post-sign `touch` +
  re-verify passes. Editing contents after signing is not safe.

## 7. Reproducibility

Claim, precisely scoped: *same source + same clang + same SDK +
`SOURCE_DATE_EPOCH` ⇒ identical file contents in the bundle.* Not
claimed: cross-SDK/cross-clang byte identity (both stamp
`LC_BUILD_VERSION`/libSystem compat versions into the Mach-O), nor
archive-byte identity of any future tarball/dmg (that needs
deterministic-tar flags, out of scope).

Mechanisms: `-g0` (no embedded paths), `SOURCE_DATE_EPOCH` mtime
normalisation (default `0`, `TZ=UTC`), `--timestamp=none`, no
random/temp filenames in outputs, `rm -rf`-then-rebuild idempotence.

Check (run twice, compare):

```sh
./build.sh >/dev/null
find build/MiniApp.app -type f -exec shasum -a 256 {} + | sort -k2 > /tmp/miniapp-build1.sha
./build.sh >/dev/null
find build/MiniApp.app -type f -exec shasum -a 256 {} + | sort -k2 > /tmp/miniapp-build2.sha
diff /tmp/miniapp-build1.sha /tmp/miniapp-build2.sha && echo "contents identical"
```

Verified 2026-12-26: both rounds identical for all three files
(`Contents/Info.plist`, `Contents/MacOS/MiniApp`,
`Contents/_CodeSignature/CodeResources`), and all mtimes read
`1970-01-01 00:00:00` at the default epoch. To pin an epoch that
survives `git` checkouts elsewhere, export
`SOURCE_DATE_EPOCH=<commit-time>` in CI.

## 8. Build, verify, run

```sh
cd TranslationLayer/apps/MiniApp
chmod +x build.sh
./build.sh
# built: …/build/MiniApp.app
# …/Contents/MacOS/MiniApp: Mach-O 64-bit executable arm64
# Non-fat file: … is architecture: arm64

# --- verify the bundle ----------------------------------------------
plutil -lint build/MiniApp.app/Contents/Info.plist          # OK
grep -n '__' build/MiniApp.app/Contents/Info.plist          # no output: no placeholder left
file build/MiniApp.app/Contents/MacOS/MiniApp               # Mach-O 64-bit executable arm64
codesign --verify --strict --verbose=4 build/MiniApp.app    # valid on disk

# --- run it the Translator way (Intel host) --------------------------
../../tl-run build/MiniApp.app/Contents/MacOS/MiniApp
# Hello from MiniApp (arm64 in .app)          (exit 0)
../../tl-info build/MiniApp.app/Contents/MacOS/MiniApp
../../tl-list-imports build/MiniApp.app/Contents/MacOS/MiniApp
```

Ways to run, and their honest limits:

| Invocation | Host | Result |
|---|---|---|
| `../../tl-run …/Contents/MacOS/MiniApp` | Intel (this repo) | ✅ Verified: prints the greeting, exit 0. This is the CI path — deterministic argv/stdout/exit code. |
| `…/Contents/MacOS/MiniApp` directly | Apple Silicon | Runs natively; stdout to the terminal. Not tested here (Intel host) — mechanism is plain `main()`, nothing arch-exotic. |
| `open build/MiniApp.app` | Apple Silicon | LaunchServices runs it detached: `LSUIElement` ⇒ no Dock presence, stdout discarded, `main` returns immediately. Appears to "do nothing" — that is correct for a console fixture, not a launch failure. |
| Direct exec / `open` | Intel | ❌ `bad CPU type in executable` (exit 127). **Expected**: arm64-only bundle on x86_64. Never use direct exec of the arm64 binary in Intel-side checks (`agents/18` §6.4) — always go through `tl-run`. |

## 9. Building a second app

```sh
APP_ID=com.example.translationlayer.minitwo ./build.sh MiniTwo
plutil -p build/MiniTwo.app/Contents/Info.plist   # CFBundleExecutable/Identifier = MiniTwo / …minitwo
../../tl-run build/MiniTwo.app/Contents/MacOS/MiniTwo   # Hello from MiniApp … (same src/main.c)
```

Verified above. Caveats: a distinct `APP_ID` per app is mandatory in
spirit (duplicate bundle ids confuse LaunchServices registration);
reusing `src/main.c` means the greeting still says MiniApp — for a real
second app, copy the whole `apps/MiniApp/` directory, give it its own
`src/main.c`, its own `APP_ID` default in `build.sh`, and its own name.
The build script itself needs no changes for that copy.

## 10. Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `bad CPU type in executable` | Running the arm64 binary directly on Intel. Use `../../tl-run …/Contents/MacOS/MiniApp`. |
| `tl-run` exit **139**, `unresolved import -> stub returning 0` | Built with `MINOS` < 12 (classic `dyld_stub_binder` binding current `tl` cannot resolve). Rebuild at the default `MINOS=13.0` (§5). |
| `codesign …: invalid signature` after the build | Something edited the bundle after signing (or `build.sh` was interrupted mid-step-5). Delete `build/` and rebuild; never hand-edit a built `.app`. |
| `plutil -lint` fails on the rendered plist | Malformed `Info.plist.in` edit. Fix the template, not the output. |
| `grep '__'` finds a placeholder in the built plist | A `__NAME__` was added to the template without a matching `sed` line (or vice versa) in `build.sh` step 3. |
| LaunchServices opens the wrong/old app | Duplicate `CFBundleIdentifier` (§9) or a stale registration (`/System/Library/Frameworks/CoreServices.framework/…/lsregister -kill -r -domain local -domain user` is the nuclear option; rebuilding under a fresh id usually suffices for fixtures). |
| `build.sh: bad app name` | Names are restricted to `[A-Za-z0-9_-]` — no spaces/dots (the repo path may contain spaces; app names may not). |

## 11. Acceptance checklist

- [ ] `rm -rf build && ./build.sh` succeeds from a clean copy of
      `apps/MiniApp/` (only `build.sh`, `Info.plist.in`, `src/main.c`
      present).
- [ ] `file` reports arm64; `lipo -info` reports a single architecture.
- [ ] `plutil -lint` OK; no `__` placeholder remains.
- [ ] `codesign --verify --strict` passes before *and* after the
      post-sign re-stamp.
- [ ] `../../tl-run build/MiniApp.app/Contents/MacOS/MiniApp` prints
      `Hello from MiniApp (arm64 in .app)` and exits 0.
- [ ] Two consecutive builds: identical SHA-256 per file (§7).

## 12. What this is not (future work, in order)

1. **A GUI app.** Adding AppKit (`NSApplicationMain`, `NSPrincipalClass`,
   `-framework AppKit`, ObjC runtime) changes the import surface and
   flags wholesale, and current `tl` will — correctly, per
   `agents/17` §1.2 — reject it at load. The bundle skeleton here is
   the shape such a spike would fill, nothing more.
2. **A distributed app.** Developer-ID signing, Hardened Runtime,
   entitlements, notarization/stapling, icons, and
   `LSMinimumSystemVersion` policy for the general public are
   `agents/14` §12 territory. The `SIGN_IDENTITY`/`SIGN_FLAGS` hooks
   are seams, not implementations.
3. **A universal binary.** `lipo`-ing an x86_64 slice in (§5) would make
   the bundle launchable on Intel *natively* — which would bypass
   `tl` entirely and prove nothing about translation. Deliberately
   omitted; arm64-only is the point of the fixture.

---

*Cross-references: `agents/18-build-system.md` (arch/`minos`/signing
facts), `agents/17-frameworks-gui.md` (why GUI bundles are out of v1),
`agents/14-signing-sandbox.md` (what guest signatures do/don't mean
under `tl`), `agents/20-integration-packaging.md` §9 (the *host*
`.app` wrapper — a different artefact from this guest bundle),
`Makefile` `guest-tests` target (the `13.0` guest flag precedent).*
