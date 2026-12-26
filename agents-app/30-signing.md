# 30 — Signing a Minimal arm64 `.app` (clang + ld, Ad-Hoc, and What the OS Would Require)

Agent 30/50 · `agents-app` series
Scope: how to build and ad-hoc-sign a minimal **arm64 guest `.app`** fixture with
`clang`/`ld` on this Intel host, what `codesign --force --sign -` does and does
not prove, what Gatekeeper/AMFI/LaunchServices would require if the same bundle
were launched *normally* (`open`), why our loader sees none of that, and what
Library Validation / Hardened Runtime mean for the **host** process when it
loads (x86_64 slices of) system frameworks such as AppKit for itself.

This complements, and does not replace: `agents/14-signing-sandbox.md` (host
signing policy, GuestGate, entitlements, risks R1–R12), `agents/17-frameworks-gui.md`
(why GUI is not v1), `agents/18-build-system.md` (verified clang/linker facts),
and `agents/20-integration-packaging.md` §9.2 (optional host `.app` wrapper).

## 0. TL;DR

- An arm64 executable produced by Apple `clang`/`ld` is **already ad-hoc
  linker-signed**: `LC_CODE_SIGNATURE` + a CodeDirectory with
  `flags=0x20002(adhoc,linker-signed)`, no CMS chain, no Team ID. That is
  enough for AMFI to consider the *pages* valid on Apple Silicon, and is a
  no-op for our loader, which never presents the guest to the kernel as an
  executable image.
- Signing the **bundle** (`codesign --force --sign - Test.app`) is a separate
  step from signing the bare executable: it binds `CFBundleIdentifier`,
  hashes `Info.plist`, and seals Resources. `codesign --verify` passing means
  "self-consistent"; `spctl --assess` still **rejects** it (verified: exit 3).
  Ad-hoc ≠ notarized ≠ Gatekeeper-acceptable for downloaded software.
- Under normal `open` on an Intel Mac this bundle fails before signatures are
  even interesting: *"incorrect executable format"* — there is no arm64 slice
  the host kernel/dyld can run. On Apple Silicon the same bundle would run
  *natively*, bypassing TranslationLayer entirely. Never confuse the two.
- Our loader bypasses `exec` of the guest completely today: `tl` reads the
  file as data (`fopen`/`fread` in `load_file`, `src/tl.c`), copies segment
  bytes into its own anonymous reservation (`map_guest`), and interprets them.
  No `execve`, no guest dyld, no AMFI page-signature check, no `syspolicyd`
  assessment, no LaunchServices. The in-tree bundle resolver
  (`resolve_app_path`, `src/tl.c`) does the smallest possible substitute —
  find `CFBundleExecutable` in `Contents/Info.plist` and load that file —
  with no signature/seal verification and no path-traversal check on the
  plist value (§4.2, §8).
- Library Validation / Hardened Runtime govern **dyld loads into the host
  process**, not guest code we interpret. System AppKit (a platform binary,
  in the dyld cache) passes validation in a Hardened-Runtime host regardless
  of Team ID — that part is fine. What validation *will* (in a properly
  Developer-ID-signed host) block is the current loader's habit of
  `dlopen`-ing paths taken from the guest (`resolve_symbol`, `src/tl.c`):
  unsigned or other-team x86_64 dylibs, and fat guest frameworks whose x86_64
  slice dyld would load natively, silently bypassing the translator.
- **Verified caveat:** on this machine (Intel, macOS 15.8.5, §7) an *ad-hoc*
  `--options runtime` host probe still `dlopen`ed an unsigned dylib and
  honoured `DYLD_INSERT_LIBRARIES`. Ad-hoc runtime signing is a local-dev
  shape, not evidence about a Developer-ID + notarized host. Test the real
  configuration before claiming enforcement.

## 1. Building a minimal arm64 `.app` with clang + ld

### 1.1 Layout (the smallest bundle LaunchServices recognises)

```
TestApp.app/
└── Contents/
    ├── Info.plist                  # required for bundle identity / open
    ├── MacOS/
    │   └── TestApp                 # CFBundleExecutable — thin arm64 Mach-O
    └── Resources/                  # optional; omit or leave empty for a fixture
```

Minimal `Info.plist` for a *fixture* (not shippable GUI metadata):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
    <key>CFBundleExecutable</key>          <string>TestApp</string>
    <key>CFBundleIdentifier</key>          <string>dev.translationlayer.testapp</string>
    <key>CFBundleName</key>                <string>TestApp</string>
    <key>CFBundlePackageType</key>         <string>APPL</string>
    <key>CFBundleShortVersionString</key>  <string>1.0</string>
    <key>LSMinimumSystemVersion</key>      <string>13.0</string>
</dict></plist>
```

| Key | Role in signing / normal open |
|---|---|
| `CFBundleExecutable` | File in `Contents/MacOS/` LaunchServices/dyld will exec. Must match the built filename exactly. TL's resolver reads the same key to locate the guest Mach-O (§4.2) — currently without sanitising the value (§8). |
| `CFBundleIdentifier` | Becomes the bundle's signing identifier when the `.app` is signed (pass it explicitly with `--identifier` in the fixture recipe below to remove ambiguity). |
| `CFBundlePackageType=APPL`, name/version | Bundle recognition and versioning; hashed into the signature seal. |
| `LSMinimumSystemVersion` | Floor check at open; use `13.0` to match the `-target arm64-apple-macosx13.0` build below. Remember arm64 macOS starts at 11.0: requesting `macosx10.15` silently stamps `minos 11.0` (Agent 18 §2). |

Deliberately omitted for a loader fixture: `NSPrincipalClass`, `NSHighResolutionCapable`,
document types, URL schemes, `LSUIElement`. An AppKit GUI binary needs the first of
those; a CLI-shaped fixture that merely *lives* in a bundle does not. (A binary that
links AppKit can be *built* this way — verified in §7 — which says nothing about
running it under `tl`; see Agent 17.)

### 1.2 Build the executable (clang driver — recommended)

```sh
SDK=$(xcrun --sdk macosx --show-sdk-path)
clang -target arm64-apple-macosx13.0 -isysroot "$SDK" \
      -O2 -Wall -Wextra \
      -o TestApp.app/Contents/MacOS/TestApp main.c
plutil -lint TestApp.app/Contents/Info.plist        # must say OK
```

`main.c` for the fixture is ordinary C (`puts(...)`, `return 7;` in the verified
run). Linking more frameworks is just `-framework AppKit` etc. on the same
command; the resulting load commands are what `tl-info` reports — and what a
future framework policy (§5) must intercept rather than pass to host dyld.

### 1.3 Equivalent split build (clang `-c` + `ld` directly)

Verified equivalent, useful when a Makefile recipe wants the link step explicit:

```sh
clang -target arm64-apple-macosx13.0 -isysroot "$SDK" -O2 -c main.c -o main-arm64.o
ld -arch arm64 -syslibroot "$SDK" -macos_version_min 13.0 -pie -e _main \
   -o TestApp.app/Contents/MacOS/TestApp main-arm64.o -lSystem
```

Notes: `-lSystem` resolves through the SDK stubs under `-syslibroot`; do not
point `-lSystem` workflows at host `/usr/lib/*.tbd` paths (there are none —
system libraries live in the dyld cache / SDK `.tbd` files). `_main` + `-pie`
yields `LC_MAIN` + `MH_PIE`, same entry shape as the driver build.

## 2. The linker already signed it: ad-hoc / linker-signed

Apple's `ld` stamps every arm64 executable it produces. Verified output for
both builds above (macOS 15.8.5, Apple clang 17.0.0 / CLT SDK 15.5):

```
$ codesign -dvv TestApp.app/Contents/MacOS/TestApp
Executable=…/Contents/MacOS/TestApp
Identifier=TestApp                          # ← executable basename, nothing to do with the plist yet
Format=app bundle with Mach-O thin (arm64)
CodeDirectory v=20400 size=384 flags=0x20002(adhoc,linker-signed) hashes=9+0 location=embedded
Signature=adhoc
Info.plist=not bound                        # ← bare-executable signature knows no bundle
TeamIdentifier=not set
Sealed Resources=none
$ otool -l … | grep -A4 LC_CODE_SIGNATURE   # dataoff/datasize → the blob in __LINKEDIT
```

Facts to internalise:

- **Why arm64, why automatic:** on Apple Silicon, AMFI requires every
  file-backed executable page to be covered by a CodeDirectory — even for
  locally built binaries. `ld` therefore emits a self-signed (ad-hoc)
  CodeDirectory of page hashes. No certificate chain is needed for the hashes
  to be *valid*; ad-hoc means "unsigned by any identity, but tamper-evident".
- **Contrast with x86_64:** the same source built `-target x86_64-…` is
  `code object is not signed at all` (verified). Nothing enforces a signature
  for x86_64 file pages at map time on Intel, so `ld` doesn't bother.
- **What it is not:** `Identifier` is the file basename, `Info.plist=not bound`,
  `Sealed Resources=none`, no entitlements, no Team ID, no requirements beyond
  the empty internal one. It authenticates *this file's pages*, not a bundle.
- **Fat binaries lose it:** `lipo -create` output is unsigned (Agent 18 §2,
  verified there); a fat fixture must be re-signed (§3) before its signature
  means anything — per-slice CodeDirectories are generated by `codesign`.

For TranslationLayer itself, this stamp is inert: `tl` never asks the kernel
to execute these pages (§4). It matters only so the fixture is also a
*well-formed* ad-hoc binary for native smoke tests on Apple Silicon, and so
the loader exercises real-world signed inputs (our parser must tolerate
`LC_CODE_SIGNATURE`/`__LINKEDIT` contents it doesn't consume).

## 3. `codesign --force --sign -` on the bundle: requirements and limits

Once all bundle content is final, sign the `.app` (not just the executable):

```sh
codesign --force --sign - \
         --identifier dev.translationlayer.testapp \
         TestApp.app
codesign --verify --strict --verbose=4 TestApp.app   # valid on disk / satisfies DR
codesign -dvv TestApp.app                            # inspect the result
spctl --assess --type execute -vv TestApp.app        # expected: rejected (see below)
```

Verified result:

```
Identifier=dev.translationlayer.testapp
Format=app bundle with Mach-O thin (arm64)
CodeDirectory v=20400 size=501 flags=0x2(adhoc) hashes=9+3 location=embedded
Signature=adhoc
Info.plist entries=6
TeamIdentifier=not set
Sealed Resources version=2 rules=13 files=0
Internal requirements count=0 size=12
```

### 3.1 What each part does

| Element | Meaning |
|---|---|
| `--sign -` | Ad-hoc identity: generate a fresh CodeDirectory (SHA-256 page hashes + special-slot hashes for requirements / Info.plist / sealed resources), leave the CMS signature empty (`Signature=adhoc`). No certificate, no Team ID, no chain to Apple Root. |
| `--force` | Replace the existing linker-signed (or prior) signature. Without it, re-signing a signed object fails. |
| `--identifier <id>` | Sets the CodeDirectory `Identifier`. For a bundle it must match `CFBundleIdentifier`; pass it explicitly in fixture scripts so the intent is recorded in the recipe, not inferred. Signing a bare executable without `--identifier` derives a generated identifier (observed: `TestApp-<cdhash>` on re-sign) — another reason to sign the bundle as the unit. |
| Bundle sealing | Signing the `.app` binds the plist (`Info.plist entries=6` above) and emits a sealed-resources table hashing every file under `Contents/Resources` (and `Contents/MacOS` non-executable files). `hashes=9+3` vs the bare executable's `9+0`: the `+3` special slots are requirements/plist/resources. File size and entitlements change the absolute numbers; the shape is the tell. |

### 3.2 Requirements (the procedural ones that actually bite)

1. **Sign last.** Any later edit — executable, `Info.plist`, any sealed
   resource — invalidates the bundle. Verified: appending a newline to
   `Info.plist` after signing makes `--verify --strict` report
   `invalid Info.plist (plist or signature have been modified)`, exit 1.
   Corollary: `strip`, `lipo`, resource copy, plist rendering all happen
   *before* the `codesign` line in the recipe.
2. **The tree must be complete and writable.** `codesign` rewrites the
   executable in place (growing `__LINKEDIT` for the blob). Build artefacts
   copied in afterwards break the seal (rule 1, applied to Resources).
3. **Sign inside-out; reach for `--deep` last, if at all.** Nested code
   (helpers in `Contents/MacOS`, embedded frameworks, XPC services) should be
   signed *individually first*, then the outer bundle, so each binary keeps
   its own identifier/entitlements. `--deep` bluntly applies the same
   identity to everything nested: convenient for a one-executable fixture
   (verified to work, and unnecessary — the non-deep bundle sign above already
   seals it), actively wrong for a host bundle containing guest binaries
   (Agent 14 §7.1) and a mask for missing per-binary entitlements. Fixture
   recipes for multi-binary guests must sign explicitly per binary.
4. **Entitlements, if used, must be a real plist file.** `--entitlements
   /dev/null` fails (`cannot read entitlement data`, verified); a valid empty
   `<dict/>` plist signs fine. For the minimal fixture, omit entitlements
   entirely — and remember §4: even a correct guest entitlements blob is
   *declared, never granted* inside our loader.
5. **No timestamp, no notarization, no ticket.** `--timestamp` attaches a
   secure timestamp to a certificate signature; ad-hoc has no certificate to
   timestamp. Nothing about `--sign -` produces anything `stapler` could
   staple or Gatekeeper could accept for a quarantined download.
6. **Don't launder provenance to make it "work".** Signing does not (and must
   not be used to) remove the `com.apple.quarantine` xattr that records a
   download. Agent 14 §7.2/§13: our code never strips quarantine; a fixture
   built locally has none to strip.

### 3.3 Hardened Runtime on a guest fixture: usually omit

```sh
codesign --force --sign - --options runtime --entitlements empty.entitlements TestApp
# → CodeDirectory v=20500 flags=0x10002(adhoc,runtime) … Runtime Version=15.5.0
```

`--options runtime` sets the `CS_RUNTIME` flag (and a runtime-version slot).
For a *guest* fixture it buys nothing under TranslationLayer (guest csflags
are never evaluated, §4) and on a real Developer-ID build it would additionally
implicate Library Validation for its own dyld loads (§5) — which is a property
of the guest's authorship, not of our test. Keep guest fixtures plain ad-hoc;
keep `--options runtime` for the **host** (Agent 14 §12), where it is required.

### 3.4 The two verdicts that must not be conflated

- `codesign --verify --strict` → **valid**: the CodeDirectory hashes match the
  bytes on disk, the plist/resource seals match. A cryptographic statement.
- `spctl --assess --type execute` → **rejected** (exit 3, verified): Apple's
  *policy* judgement (`syspolicyd`/Gatekeeper rules): no trusted chain, no
  notarization ticket. Ad-hoc will always land here. Any recipe or doc that
  treats a passing `--verify` as "users can open this" is wrong.

## 4. Normal `open` vs. our loader: what the OS requires, and why we bypass it

### 4.1 Normal launch, layer by layer

What `open TestApp.app` / Finder double-click actually traverses:

| Layer | Requirement | This fixture on Intel (verified) |
|---|---|---|
| **Arch selection** | A slice matching the host (or Rosetta-translatable) must exist. | ❌ Thin arm64: `open` → *"cannot be opened because it has an incorrect executable format"* (exit 1); direct exec → `bad CPU type` (127). Signature quality is irrelevant at this layer. |
| **LaunchServices / bundle** | `Info.plist` valid, `CFBundleExecutable` present + executable, `LSMinimumSystemVersion` ≤ OS. | ✅ (well-formed bundle). Also where arguments/environment for a GUI launch are assembled. |
| **AMFI (kernel exec)** | Executable slice pages covered by a valid CodeDirectory; tampered/unsigned-on-AS pages → kill (`Code Signature Invalid`). Entitlements honoured only from a trusted signature. | Linker-signed ad-hoc *passes* page validity on Apple Silicon (that is its purpose). On Intel this gate is never reached for arm64. |
| **Gatekeeper (`syspolicyd`)** | For *quarantined* (downloaded) software: Developer ID chain to Apple Root, secure-timestamped signature, Hardened Runtime flag, notarization (stapled ticket or online check), nested-code rules, XProtect scan. | ❌ Ad-hoc: `spctl` rejected. A locally built, non-quarantined ad-hoc app on Apple Silicon can run natively without notarization — AMFI yes, Gatekeeper evaluation normally not triggered. Don't design distribution around that exception. |
| **dyld + Library Validation** | Under Hardened Runtime, every loaded dylib must be platform, same-Team, or validation-disabled-by-entitlement (§5). | n/a here (never reaches dyld on Intel). |
| **Session services** | WindowServer connection, TCC prompts, sandbox profile — all keyed to the *executable's* audit token (signature + bundle ID). | A translated guest presents the *host's* token for all of these (Agent 14 §9, Agent 17 §5). |

### 4.2 Why our loader evaluates none of it

The path `tl-run` actually takes for `…/Contents/MacOS/TestApp`:

1. `load_file` (`src/tl.c:203`): `fopen(path,"rb")` + `fread` the whole file
   into a `malloc` buffer; parse fat/thin header, load commands, entry.
   **The kernel sees a data read.** There is no `execve` of the guest, no
   `dyld` involvement, no `syspolicyd` consultation — Gatekeeper evaluates
   *launches and library loads*, and this is neither.
2. `map_guest` (`src/tl.c:411`): reserve anonymous VA, `memcpy` each segment's
   file bytes in, `mprotect` to the segment's `initprot`. (Current code copies
   rather than file-mapping the guest; either way the bytes are *our copies in
   anonymous pages*, never the signed file pages AMFI validates. On Intel,
   anonymous pages face no page-signature enforcement; the arm64 bytes in an
   RX page are simply never executed — the interpreter reads them as data.)
3. Fixups/binds are applied by our code; imports resolve to host x86_64
   functions via trampolines (`resolve_symbol` → `dlsym` on host libSystem,
   §5.3). Guest PC never becomes host PC pointing at guest bytes.

Consequences, stated plainly (Agent 14 §1–2): guest signature validity,
guest entitlements, guest Hardened Runtime / Library Validation, guest
sandbox profile, and quarantine-based Gatekeeper assessment are **all
skipped by construction**. The only signature the OS ever validated is the
*host's*, at the moment the user ran `tl` itself. If a future backend executed
guest arm64 natively on Apple Silicon, AMFI would start mattering again —
that variant needs its own design (Agent 14 §3.3); do not drift into it.

Two practical corollaries for the `.app` work:

- **Bundle resolution is ours now, and it is minimal.** `resolve_app_path`
  (`src/tl.c:1762`) reads `Contents/Info.plist` (XML via `strstr`, or a
  bplist walk), takes `CFBundleExecutable`, and `snprintf`s
  `Contents/MacOS/<value>` — verified working: `./tl-run TestApp.app` runs
  the fixture (exit 7), as does the explicit Mach-O path. But the value is
  unsanitised (a plist containing `../../…` escapes `Contents/MacOS/`), the
  sealed-resources/signature state of the bundle is never consulted, and the
  file is then re-opened by path in `load_file` (no open-once/hash/`fstat`
  binding). Normal `open` gets all of that from LaunchServices for free;
  §8 lists the hardening still owed. Passing the explicit
  `Contents/MacOS/<exe>` path remains the unambiguous form for tests.
- **Running the fixture natively on Apple Silicon bypasses TL.** Any
  "the `.app` works" test on an AS machine proves the guest, not the
  translation. Fixture goldens for TL must be produced on Intel under `tl-run`
  (Agent 20 §7.1) or recorded from a reference AS run — and labelled which.

## 5. Library Validation & Hardened Runtime: the host loading framework code

### 5.1 Three different "loads" that are easy to conflate

| Load | Mechanism | Governed by |
|---|---|---|
| **(a)** Guest arm64 framework code (`LC_LOAD_DYLIB …/AppKit.framework/…` in the guest) | Interpreted/translated by TL; its functions become trampoline targets or proxy calls. Host dyld never loads arm64 code into an x86_64 process — it *can't*. | Our allowlist/policy (Agent 14 §5, §11.3). Guest LV/HR flags: ignored. |
| **(b)** Host x86_64 framework code loaded into the `tl` process (`dlopen("/usr/lib/libSystem.B.dylib")`, linked AppKit/Foundation/libobjc) | Real dyld load into the host address space; initialisers run; objects live in the host ObjC runtime. | Host's signature: Hardened Runtime + Library Validation as signed (§5.2). This is the load this section is about. |
| **(c)** A future JIT emitting x86_64 code | `MAP_JIT` pages executed as host code. | Host `allow-jit` entitlement + W^X (Agent 14 §3.2). Interpreter-only v1: not applicable yet. |

### 5.2 What Hardened Runtime + Library Validation do to (b)

With a Developer-ID-signed, `--options runtime` host (the shippable shape,
Agent 14 §12), dyld enforces — for every dynamic library the host process
loads, at link time and at `dlopen`:

- **Platform binaries always pass.** AppKit, Foundation, CoreFoundation,
  libobjc, libSystem — Apple-signed platform code (mostly dyld-cache slices
  on modern macOS; there is often no file to open). Team ID mismatch is
  irrelevant. **A Hardened-Runtime host may link and use AppKit freely**;
  verified shape: an x86_64 probe linked `-framework AppKit`, signed
  `--sign - --options runtime`, resolves `NSApplication`/`NSView` and runs.
- **Same-Team binaries pass.** A helper dylib or XPC service signed by our
  Team ID and embedded in the host bundle (signed inside-out, §3.2 rule 3)
  loads fine. This is the intended way to ship host-side plugins/helpers.
- **Unsigned / other-Team dylibs fail**, unless that specific binary carries
  `com.apple.security.cs.disable-library-validation`. That entitlement is
  per-binary: grant it to a plugin-hosting helper if genuinely needed, never
  blanket-grant it to the UI/host binary (Agent 14 §5–6). Note the trap for
  third-party SDK frameworks signed by *their* teams: under LV they don't
  load into our HR process at all — static-link them, host them in a helper
  with the entitlement, or sign them ourselves where licensing permits.
  Decide per-framework, explicitly; do not discover it at notarization.
- **Environment injection is off.** `DYLD_INSERT_LIBRARIES`, `DYLD_LIBRARY_PATH`
  and friends are suppressed for HR processes without
  `com.apple.security.cs.allow-dyld-environment-variables` (never ship that
  entitlement, Agent 14 §13). Debugging such a host needs a dev identity with
  `get-task-allow` — dev builds only, never release.
- **Unsigned executable memory is killed.** Relevant to (c)/JIT and to any
  host framework that itself JITs or `dlopen`s generated code: needs
  `allow-jit` (preferred) scoped to the binary that emits code.

### 5.3 The current loader's exposure: `dlopen` with guest-derived paths

`resolve_symbol` (`src/tl.c:106–129`) today does, in order: host libSystem
by fixed path, `dlsym(RTLD_DEFAULT)`, then **`dlopen(g_libs[i])` for every
`LC_LOAD_DYLIB` path collected from the guest**, `RTLD_NOW|RTLD_GLOBAL`.
For libSystem-only CLI guests this is benign. For a guest `.app` linking
frameworks it means:

- A guest path `/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit`
  resolves, in the host, to the **x86_64 slice** — load (b) above. Platform
  binary ⇒ passes even strict LV. It *works* — indeed the verified
  AppKit-linked arm64 probe (§7) runs its `NSLog` under current `tl` this
  way — but it silently joins the *host* ObjC runtime (Agent 17 §3.2
  split-brain): guest `id`s, host `Class` tables, callbacks into interpreted
  guest code. "dyldSS loaded it" is not "the framework call is correct".
- A guest path pointing at a **fat framework/dylib with an x86_64 slice**
  would load that slice natively, bypassing translation, trampolines, and
  mediation entirely (Agent 14 §5 accident case). Under a real HR+LV host,
  an unsigned/other-Team slice would be *refused* — fail-closed, good — but
  an Apple-platform or same-Team one would still load. LV is not a substitute
  for our own allowlist.
- A guest path that is attacker-controlled (`@rpath/…`, relative, symlinked)
  is a confused-deputy primitive (Agent 14 R6).

**Required posture (for whichever agent owns framework loading):** the set of
host libraries ever handed to `dlopen` is a compile-time allowlist
(`/usr/lib/libSystem.B.dylib` today; any future framework entry added
deliberately, by fixed system path, with its trampoline/proxy semantics
designed). Guest load-command paths are *names to be matched against that
table*, never paths to open. Frameworks not in the table → stub/reject per
Agent 08/Agent 17 policy, loudly. This rule stands regardless of how the host
is signed; LV (§5.2) is defence-in-depth behind it, not the mechanism.

### 5.4 Host identity side-effects of loading AppKit from our process

Once (b) runs inside the host process, everything framework code does is
attributed to the host's audit token: WindowServer connection, TCC prompts
(screen recording, accessibility, …), pasteboard, `NSApplication` activation
policy, helper-process spawns by frameworks (WebKit/GPU XPC services, which
then must themselves satisfy HR/LV/sandbox as *our* bundle's code). There is
no way to lend a guest its own identity here (Agent 17 §5, Agent 14 §9);
brokered-GUI work, if it ever happens, runs visibly as the host/broker.
Loading AppKit *headlessly* (classes exist, no `NSApplicationMain`) minimises
but does not eliminate this: initialisers and any accidental
`+[NSApplication sharedApplication]` still initialise against host identity.

### 5.5 The ad-hoc experiment — and why it must not be generalised

Verified on the §7 host: an x86_64 probe signed
`--sign - --options runtime` (flags `0x10002(adhoc,runtime)`, empty Team ID)
successfully `dlopen`ed both an *unsigned* and an *ad-hoc* x86_64 dylib, and
honoured `DYLD_INSERT_LIBRARIES` (inserted constructor ran). I.e. ad-hoc
runtime signing did **not** reproduce Developer-ID Library Validation /
injection restrictions locally. The mechanisms are keyed to a trusted,
validated signature (Team ID chain); an ad-hoc CodeDirectory satisfies
hash-validity checks (§3.4) without engaging the entitlement/LV policy
machinery. Two rules follow:

1. Local ad-hoc probes prove *plumbing* (framework resolves, classes exist),
   never *policy*. HR/LV claims must be re-verified with the release
   Developer-ID + notarized build, on the release host shape.
2. Today's host built by the top-level `Makefile` is **not signed at all**
   (`codesign -dvv ./tl` → `code object is not signed at all`; `-arch x86_64`,
   no signing step). Locally on Intel that loads anything — which is exactly
   why the §5.3 allowlist must be enforced in loader code, not assumed from
   the OS, until/unless the shipped host signing lands (Agent 14 §12).

## 6. Recipe checklist (fixture-side)

```sh
# 1. Stage the bundle tree; write Info.plist; plutil -lint it.
# 2. Build the arm64 executable into Contents/MacOS/ (§1.2 or §1.3). chmod +x.
#    (Optional: strip / add resources — all before signing.)
# 3. Inspect the linker signature:  codesign -dvv …/MacOS/<exe>   (adhoc,linker-signed)
# 4. Sign the bundle, last:         codesign --force --sign - --identifier <CFBundleIdentifier> <X>.app
#    (multi-binary guests: sign nested code individually first, then the bundle; no --deep)
# 5. Verify seal:                   codesign --verify --strict --verbose=4 <X>.app
# 6. Expect policy rejection:       spctl --assess --type execute -vv <X>.app   # ad-hoc ⇒ rejected
# 7. Run under TL:                  ./tl-run <X>.app                           # via resolver (§4.2)
#                                   ./tl-run <X>.app/Contents/MacOS/<exe>       # explicit Mach-O path
# 8. (Apple Silicon only, optional native smoke:  open <X>.app  — proves the guest, not TL.)
```

Pass/fail reading: step 5 failing = you've edited after signing (rule §3.2.1).
Step 6 "succeeding" on an ad-hoc bundle means you're on a context where
assessment didn't run — never treat it as distribution readiness. Step 7
exit/stdout must match the golden; step 8 must never be the proof a TL test
report depends on.

## 7. Verification record (this machine)

Host: Intel x86_64, macOS 15.8.5 (24H350), Apple clang 17.0.0 (CLT only),
SDK `MacOSX.sdk` → 15.5. All experiments in a scratch directory; nothing in
the repo was modified for them.

| Claim | Command → observed |
|---|---|
| arm64 link ⇒ linker-signed | `clang -target arm64-apple-macosx13.0 …` → `flags=0x20002(adhoc,linker-signed)`, `Identifier=<basename>`, `Info.plist=not bound`; `LC_CODE_SIGNATURE` present. Manual `ld -arch arm64 -pie -e _main` ⇒ identical shape. |
| x86_64 link ⇒ unsigned | `clang -target x86_64-…` → `code object is not signed at all`. |
| Bundle sign binds plist/resources | `codesign --force --sign - --identifier dev.translationlayer.testapp Test.app` → `flags=0x2(adhoc) hashes=9+3`, `Info.plist entries=6`, `Sealed Resources version=2 … files=0`; `--verify --strict` → valid. |
| Post-sign edit breaks seal | append `\n` to signed `Info.plist` → `--verify` exit 1, `invalid Info.plist`. |
| Verify ≠ Gatekeeper | `spctl --assess --type execute` on the verified bundle → `rejected`, exit 3. |
| Normal open on Intel | `open Test.app` → `incorrect executable format`, exit 1; direct exec → `bad CPU type`, exit 127. |
| TL path today | `./tl-run Test.app` → fixture output, exit 7 (guest's), via `resolve_app_path`; explicit `…/Contents/MacOS/TestApp` path identical. (Pre-resolver builds returned 126 for the bundle path.) |
| Resolver traversal (current) | `CFBundleExecutable` rewritten to `../../../TestApp-manual-ld` (outside the bundle, signature now invalid) → still runs, exit 7. The seal is ignored and the path unchecked — §8. |
| `--options runtime` (ad-hoc) | flags `0x10002(adhoc,runtime)`, `Runtime Version=15.5.0`, CodeDirectory v20500; `/dev/null` entitlements file → `cannot read entitlement data`. |
| AppKit-linked arm64 builds | `clang -target arm64-… -framework AppKit` (ObjC, ARC) builds clean, linker-signed, loads AppKit/Foundation/libobjc/CoreFoundation per `otool -L`. Under current `tl` its `NSLog` runs via host-slice trampolines — see §5.3 for why that is not a GUI green light. |
| Host AppKit under HR-shaped sign | x86_64 `-framework AppKit` probe, `--sign - --options runtime` → resolves `NSApplication`, `NSView`, exits 0. |
| Ad-hoc HR ≠ LV enforcement | same-signed probe `dlopen`s unsigned/ad-hoc dylibs and honours `DYLD_INSERT_LIBRARIES` (constructor ran). Unsigned host identical. |

## 8. Open items for sibling agents

- **Bundle resolver hardening:** a resolver now exists in-tree
  (`resolve_app_path`, §4.2) but must still: reject `CFBundleExecutable`
  values containing `/` or `..` and canonicalise inside `Contents/MacOS/`
  (symlink escape, Agent 14 R5); open-once + hash + `fstat`-recheck from the
  same fd instead of re-opening by path in `load_file`; and replace the XML
  `strstr` plist scrape with a real plist parse. Decide and document whether
  bundle-signature validity (`SecStaticCode`, Agent 14 §4.2) is a GuestGate
  input — for a *fixture* it is advisory only; nothing may silently become a
  kernel-equivalent grant.
- **Framework loader:** replace the `dlopen(g_libs[i])` fallback (§5.3) with
  the fixed allowlist before any `.app` fixture links a non-libSystem
  framework in CI; add a regression fixture whose `LC_LOAD_DYLIB` names a
  fat/unsigned dylib and assert it is *not* loaded natively.
- **Host release signing test:** one manual gate with a real Developer-ID +
  Hardened Runtime + notarized host build exercising: AppKit platform load
  (pass), unsigned plugin `dlopen` (fail), `DYLD_INSERT_LIBRARIES`
  (ignored). Record results against §5.5; ad-hoc results do not substitute.
- **Fat guest bundles:** confirm the resolver+signing interaction per-slice
  (lipo strips → bundle re-sign seals the fat binary; TL extracts the arm64
  slice itself, `src/tl.c:208`). Slice-hash (not path) remains the consent
  key (Agent 14 §7.2).

## References

Apple documentation topics (consult current SDK/docs): "Hardened Runtime",
"Library Validation", "Notarizing macOS software…" (`notarytool`/`stapler`),
"Gatekeeper"/`syspolicyd` (`spctl --assess`), CodeDirectory/Code Signing
(`codesign -dvv`, `LC_CODE_SIGNATURE`), entitlements `allow-jit`,
`disable-library-validation`, `allow-dyld-environment-variables`,
`get-task-allow`. Internal: `agents/14-signing-sandbox.md` (policy, risks,
host checklist), `agents/17-frameworks-gui.md` (ObjC/WindowServer limits),
`agents/18-build-system.md` §2 (linker-signing and `minos` facts, first
verified there), `agents/20-integration-packaging.md` §9.2–9.3 (host `.app`
wrapper and `open -a` caveats).
