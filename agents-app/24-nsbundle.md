# 24 — Host `NSBundle.mainBundle` when the host executable is `tl` itself

## Decision summary

| Question | Answer |
|---|---|
| How is host `mainBundle` derived? | Not from `argv[0]`, not from a `DYLD_*` variable. CoreFoundation takes the **absolute executable path as exec'd** (`_NSGetExecutablePath()`, symlink components preserved), recognises bundle layouts in it (`.app/Contents/MacOS/<exec>`, flat `<bundle>/<exec>`, `.framework/Versions/<v>/<exec>`), and otherwise uses the executable's **containing directory** as a pseudo-bundle. The result is created lazily and cached for the life of the process. |
| What does guest code see under `tl` today? | `tl` is a bare file (`Makefile`: `cp tl tl-run` etc. at the repo root), currently not even linked against Foundation (`src/tl.c` `resolve_symbol()` only `dlopen`s libSystem + `RTLD_DEFAULT`). The moment host Foundation/AppKit code runs in the `tl` process, `[NSBundle mainBundle]` describes **`tl`'s directory** — no `.app`, usually an empty info dictionary. There is no `.app` unless `tl` is deliberately launched through one. |
| Can `argv[0]` spoof it? | **No.** Changing `argv[0]` (`exec -a`, `posix_spawn` argv, bare names) changes only what reads the argv string directly. `_NSGetExecutablePath()`, `_dyld_get_image_name(0)` and even `getprogname()` ignore it (verified, §6). `tl` already sets *guest* `argv[0]` correctly (the typed token, per `agents-app/03` §7) — that fixes guest code reading its own argv, nothing host-side. |
| Can a `DYLD_*` variable spoof it? | **No supported one.** No `DYLD_*` variable rewrites dyld image 0 after launch; `DYLD_EXECUTABLE_PATH` does not exist as a dyld input and was verified inert. `DYLD_INSERT_LIBRARIES` interposition is the only env-shaped lever and is experimental/unreliable for internal dyld-cache calls (§4.1). |
| What *does* work? | **Exec-path layout** — the kernel/dyld truth. Launch `tl` *through* a guest-shaped path (`<Guest>.app/Contents/MacOS/<CFBundleExecutable>`, real file, hardlink, or symlink) and `mainBundle`, `resourcePath` and the info dictionary automatically describe the guest bundle. Symlink suffices for `NSBundle`; a real file/hardlink also makes `_dyld_get_image_name(0)`/`proc_pidpath()` agree. A trampoline-level lie (§4.3) is the alternative for headless use. |

Cross-references: `agents/17-frameworks-gui.md` (GUI rejected in v1; identity/TCC §5, §7),
`agents/20-integration-packaging.md` §9.2 (`.app` wrapper), `agents-app/03-bundle-paths.md`
(guest target resolution; guest `argv[0]` = typed token), `agents/14-signing-sandbox.md`
(never present guest identity to host security services).

---

## 1. How the host derives `mainBundle`

### 1.1 Three different "executable paths" — do not conflated them

Every process has several path-like facts, set by different mechanisms:

| Channel | Set by | Symlink behaviour | `argv[0]` spoof? |
|---|---|---|---|
| `_dyld_get_image_name(0)`, `proc_pidpath(getpid())` | kernel/dyld at `execve`: the vnode actually executed, canonicalised | **Resolved** — a symlink inside `Foo.app` reports the real target path | Ignored |
| `_NSGetExecutablePath(buf)` | dyld, from the path used to exec, made absolute (relative and `PATH` launches are absolutised against the launch cwd) | **Preserved** — reports the symlink path as exec'd (SDK header: "*not* a 'real path'") | Ignored |
| `argv[0]` string | whoever called `execve`/`posix_spawn` — any string at all | Whatever was passed | — (it *is* the spoof) |
| `getprogname()` | libSystem, from the executable path's basename | Symlink's basename | Ignored (verified: `argv[0]="TotallyDifferentName"` still yielded the real basename) |

`_dyld_get_image_header(0)` returns the host main executable's `mach_header` —
under `tl` that is `tl`'s own x86_64 header, never the guest's slid arm64 image
(`src/tl.c` `map_guest()` maps the guest at `g_image_actual`, unknown to dyld).

### 1.2 The CFBundle algorithm (observed behaviour)

`CFBundleGetMainBundle()` / `[NSBundle mainBundle]` proceed roughly as:

1. Compute the executable path via `_NSGetExecutablePath()` (absolute,
   symlink-preserving — *not* `_dyld_get_image_name(0)`, see §6 cases C/D).
2. Match bundle layout patterns in that path:
   - `…/<X>.app/Contents/MacOS/<exec>` → bundle = `…/<X>.app`,
     `resourcePath = <X>.app/Contents/Resources`,
     info dictionary = `<X>.app/Contents/Info.plist`.
   - Flat `…/<X>.app/<exec>` (legacy/iOS-style) → bundle = `…/<X>.app`,
     info = `<X>.app/Info.plist`, resources at the bundle root.
   - `…/<X>.framework/Versions/<v>/<exec>` → bundle = `…/Versions/<v>`,
     resources under `Versions/<v>/Resources`.
     The exec basename does **not** have to equal `CFBundleExecutable`;
     the pattern is positional, not name-checked.
3. Otherwise (plain binary): bundle = **the containing directory itself**,
   `resourcePath` = that directory, and an `Info.plist` sitting in that
   directory is still picked up as the info dictionary if present.
4. The bundle is created lazily on first Foundation/CoreFoundation use and
   **cached as a singleton**. There is no public setter; whichever code
   touches it first freezes the answer for the process.

Consequences that matter downstream: `bundlePath`, `bundleURL`,
`executablePath`, `resourcePath`, `pathForResource:ofType:`,
`infoDictionary` (`CFBundleIdentifier`, `CFBundleExecutable`,
`NSPrincipalClass`, …), localisations, built-in plug-ins/frameworks paths —
all of it flows from step 2/3. AppKit additionally keys its identity
(`NSPrincipalClass` from the info dictionary, bundle ID, Dock name,
activation) off the same object.

## 2. What happens when the host executable is `tl`

### 2.1 Today: a pseudo-bundle named after `tl`'s directory

As built (`Makefile` lines 8–18: one `tl` binary, `cp` copies `tl-run`,
`tl-info`, `tl-list-imports`, all bare files):

```console
$ /path/to/TranslationLayer/tl-run <guest>     # host Foundation, if ever loaded:
mainBundle.bundlePath     = /path/to/TranslationLayer
mainBundle.resourcePath   = /path/to/TranslationLayer
mainBundle.executablePath = /path/to/TranslationLayer/tl-run
infoDictionary.CFBundleIdentifier = nil        # empty: no Info.plist there
```

So: **no, the bundle is not "the `tl` app" — there is no app.** It is a
directory pseudo-bundle (step 3 above) whose contents are the translator's
own build artefacts. Resource lookups would search the build tree;
`NSPrincipalClass` is nil, so a naive `NSApplicationMain` cannot even pick
an application class. Note `tl` does not link Foundation today —
`resolve_symbol()` (`src/tl.c:104`) `dlopen`s `/usr/lib/libSystem.B.dylib`
and falls back to `RTLD_DEFAULT`, stubbing misses to 0 — so this only
bites once host Foundation/AppKit/libobjc code is dlopen'd or linked for
the GUI/headless work. At that moment this section becomes load-bearing.

### 2.2 The split-brain the guest lives in

Under `tl` the guest simultaneously inhabits four inconsistent truths:

| Guest observation channel | Value under `tl` |
|---|---|
| Its own Mach-O bytes / memory image | The real arm64 guest, slid to `g_image_actual` |
| Guest stack `argv[0]` (built in `run_mode()`, `src/tl.c:1552`ff.) | The token as typed (per `agents-app/03` §7 — e.g. `Foo.app`, *not* `Foo.app/Contents/MacOS/Foo`) |
| Host `[NSBundle mainBundle]` / `CFBundleGetMainBundle()` (via trampoline to x86_64 Foundation) | `tl`'s containing directory, empty info |
| Host `_NSGetExecutablePath()` / `_dyld_get_image_name(0)` / image 0 header (via trampoline to libSystem) | `tl`/`tl-run`'s path and x86_64 `mach_header` |

Guest code that locates resources the modern way
(`[[NSBundle mainBundle] pathForResource:…]`) therefore silently searches
the translator's install directory. Guest code that derives paths from
`argv[0]` gets the typed token instead. Neither is the guest `.app`.

### 2.3 If `tl` is packaged in its own `.app` (Agent 20 §9.2)

The optional wrapper puts a shim at
`TranslationLayer.app/Contents/MacOS/TranslationLayer` which `exec`s
`../Resources/bin/tl-run "$@"`. Beware the second exec:

| Actually executed file | `mainBundle` |
|---|---|
| `TranslationLayer.app/Contents/MacOS/TranslationLayer` (the shim, if it stayed the process) | `TranslationLayer.app`, with `tl`'s own Info.plist (its bundle ID/version) |
| `TranslationLayer.app/Contents/Resources/bin/tl-run` (the real binary after the shim's exec) | **Not a bundle root at all** — `…/Contents/Resources/bin` is not matched by any layout pattern; pseudo-bundle = that `bin` directory, empty info |

Either way it describes the translator, never the guest. Packaging `tl`
in an `.app` changes *which wrong answer* Foundation gives, not whether it
is wrong.

## 3. Influencing via `argv[0]` — settled: no

- Host side: `exec -a Foo.app/Contents/MacOS/Foo tl-run …`, `posix_spawn`
  with a forged argv, or `PATH` invocation all leave
  `_NSGetExecutablePath()`, `_dyld_get_image_name(0)`, `proc_pidpath()` and
  `getprogname()` untouched (§6 cases E/F/H). CFBundle never consults
  `argv[0]`.
- Guest side: already correct and already decided. `tl` constructs guest
  `argv[0]` from the typed token (`src/tl.c:1603`), per `agents-app/03` §7;
  rewriting it to the resolved `Contents/MacOS/<exec>` was explicitly
  rejected there. `argv[0]`-relative guest resource derivation is thus a
  known, accepted divergence — bundle-aware guests must use `NSBundle`,
  which is this document's subject.
- One host exception: `tl`'s own `main()` mode dispatch sniffs
  `argv[0]`'s basename for `tl-run`/`tl-info`/`tl-list-*`
  (`src/tl.c:1586`). That is `tl` listening to its own argv, not
  Foundation — but it matters for the re-exec design in §4.2: a staged
  executable named after the *guest* will not match those substrings, so
  re-exec must pass an explicit `run` mode argument rather than rely on
  the basename dispatch.

## 4. Influencing for real

### 4.1 `DYLD_*` environment — settled: no supported lever

dyld consumes `DYLD_*` for the **host** process before `main`. Relevant
variables and why none of them move `mainBundle`:

| Variable | Effect | Moves image 0 / `mainBundle`? |
|---|---|---|
| `DYLD_LIBRARY_PATH`, `DYLD_FALLBACK_LIBRARY_PATH`, `DYLD_FRAMEWORK_PATH`, `DYLD_FALLBACK_FRAMEWORK_PATH`, `DYLD_ROOT_PATH` | Where dyld searches for the host executable's dylibs/frameworks; also backs `@executable_path`/`@loader_path`/`@rpath` resolution **for host images** (anchored at `tl`'s path) | No — they choose *which files load*, not the main executable's identity. (And guest arm64 frameworks must never be loaded into the x86_64 host process at all.) |
| `DYLD_IMAGE_SUFFIX`, `DYLD_PRINT_IMAGES`/`_TO_FILE`, `DYLD_PRINT_OPTS` … | Diagnostics / load-search tweaks | No (verified inert for all §1.1 channels) |
| `DYLD_EXECUTABLE_PATH` | Does not exist as a dyld input | No (verified; any such name is just an env string the guest would see via `getenv`) |
| `DYLD_INSERT_LIBRARIES`, `DYLD_FORCE_FLAT_NAMESPACE` | Preload/interpose host dylibs into `tl` | The only env-shaped lever: an interposer defining `_NSGetExecutablePath` etc. *might* fool some callers, but Foundation/CoreFoundation calling through the dyld shared cache may bind internally and bypass interposition. Unguaranteed, requires its own probe programme, and is a code-injection surface — **never propagate guest-controlled `DYLD_*` into the host process** (cf. `agents/14`); `TL_*` scrubbing for the guest env (`agents/13` §2) needs the same treatment here. SIP/hardened-runtime `library-validation` on a packaged `tl` may strip or reject inserts outright. |

### 4.2 Route A (recommended for GUI): exec-path layout — launch `tl` through the guest's path

The only kernel-truth lever: make the host process's executable path
*be* a guest-shaped path, so every §1.1 channel (except the header's
contents and the code signature) reports the guest bundle.

Design sketch (a launcher concern, **not** part of `agents-app/03`'s
read-only target resolver — staging writes files and must be opt-in):

1. Resolve the guest target per `agents-app/03` → resolved exec `R` and,
   for bundle guests, bundle root `B` and `CFBundleExecutable` name.
2. Build a staged bundle in a private temp dir (e.g. `mkdtemp` 0700 —
   never a predictable `/tmp` name):

   ```
   <stage>/<Guest>.app/Contents/MacOS/<CFBundleExecutable>  → tl (see kinds below)
   <stage>/<Guest>.app/Contents/Info.plist                  → symlink/copy of guest's
   <stage>/<Guest>.app/Contents/Resources                   → symlink to guest's
   <stage>/<Guest>.app/Contents/Frameworks                  → symlink to guest's (if any)
   ```
   Flat bundles get the analogous `<stage>/<Guest>.app/<exec>` layout.
3. `execve()` the staged path with an **absolute** path, explicit mode,
   and the original guest argv preserved after it:
   `[stagedPath, "run", R, guestArgs…]` — explicit `run` because the
   staged basename is the guest's exec name, defeating `tl`'s
   `argv[0]` mode sniffing (§3). Guard against re-exec loops with a
   `tl`-private env marker set for the child and stripped from the
   guest-visible environment (same scrubbing discipline as `TL_*`).
   Do this **before** any Foundation/AppKit load, so the cached
   `mainBundle` singleton is born guest-shaped (§1.2 step 4).

Kinds of staged exec, compared (all verified, §6):

| Kind | `mainBundle`/info | `_dyld_get_image_name(0)` / `proc_pidpath` | `getprogname()` | Notes |
|---|---|---|---|---|
| Real copy of `tl` | ✔ guest bundle | ✔ staged path | guest exec name | `tl` is ~68 KiB; copies are cheap and cacheable per guest. Signature in the file travels with the copy. |
| Hardlink to installed `tl` | ✔ | ✔ staged path | guest exec name | Zero data copied; needs same-volume staging, and shares an inode with the install (upgrades/`rm` semantics couple the two). |
| Symlink → installed `tl` | ✔ (CFBundle uses the exec'd path, §1.1) | ✘ canonical `tl` path | guest exec name (link basename) | Cheapest and leaves the guest bundle pristine, but dyld-name/`proc_pidpath` consumers still see `tl`. |
| **In-place overwrite of the guest's own `Contents/MacOS/<exec>`** | ✔ | ✔ | ✔ | **Rejected.** Destroys the guest binary, breaks its code-signature seal, and mutates user data; restore-on-exit is racy and lossy on crash. Stage a copy/tree instead. |

Known divergences that staging does *not* remove — state them, don't hide
them:

- `mainBundle.bundlePath` is the **staged** absolute path, not the guest's
  real location. Resource *lookups* work (symlinked `Resources`), but
  guest code that string-compares the bundle path, or writes into
  `Contents/` expecting the real bundle, sees the staging tree. Writes
  belong in the container/sandbox, not the bundle — and under `tl` there
  is no sandbox to redirect them.
- Image 0's `mach_header` is still `tl`'s x86_64 header (`cputype`,
  load commands, `LC_UUID` all wrong); only its *name* is guest-shaped.
- The process's code signature / audit token remains `tl`'s. Path layout
  must never be used to claim the guest's identity to TCC, WindowServer
  or LaunchServices (`agents/17` §5/§7, `agents/14`). This route fixes
  **resource and info-dictionary lookup**, not security identity.

### 4.3 Route B (headless/stubbing): trampoline-level answers

For the `agents/17` v2 headless world (guest ObjC, stubbed Foundation),
`tl` can lie at the import boundary it already mediates
(`resolve_symbol()` / `host_call_dispatch()` in `src/tl.c`): special-case
`_NSGetExecutablePath`, `_dyld_get_image_name(0)`,
`_dyld_get_image_header(0)`, `getprogname`, `proc_pidpath`, and vend a
host `[NSBundle bundleWithPath:<guestBundle>]` where `[NSBundle
mainBundle]`/`CFBundleGetMainBundle` was asked for. Advantages: no
staging, no re-exec, works for bare-file guests. Hard limit: **only
guest-originated calls through the trampoline see the lie.** Host
Foundation/AppKit code calling `mainBundle` *internally* (nib loading,
resource lookup inside AppKit, `NSApplication` setup) reads the real,
cached `tl` pseudo-bundle. Route B is therefore sufficient for stubbed
headless Foundation and insufficient alone for real AppKit — which is
the GUI spike's problem, where Route A (or A+B combined) applies.

## 5. Recommendation

| Scenario | Route |
|---|---|
| CLI guests today (v1) | None. Foundation is not loaded; `mainBundle` never materialises. Record the divergence (§2.2) in known-limitations. |
| Headless Foundation/ObjC stubs (`agents/17` v2) | Route B trampoline answers. Cheap, testable per-symbol, no process surgery. |
| GUI spike (`agents/17` v3) | Route A staged exec (real copy or hardlink preferred over symlink so dyld-name/`proc_pidpath` agree), **plus** Route B for `_dyld_get_image_header(0)` and any remaining dyld-image queries. Revisit `DYLD_INSERT_LIBRARIES` only with probe evidence, behind the env-scrubbing rules of §4.1. |
| `argv[0]` / `DYLD_*` spoofs | Do not build anything on them; §3/§4.1/§6 are the evidence. |

## 6. Verification (probe evidence)

Method: a minimal Foundation probe binary printing every §1.1 channel plus
`mainBundle` fields, built and run on macOS 15.8.5 (x86_64, the project's
primary host per `agents/20` A1), varying only how the *same* binary was
exec'd. Results, condensed:

| Case | `_NSGetExecutablePath` | `_dyld_get_image_name(0)` | `mainBundle.bundlePath` | Info ID |
|---|---|---|---|---|
| A. Bare absolute path | bare path | bare path | containing dir | nil |
| B. Real file in `Foo.app/Contents/MacOS/` + plist | in-bundle path | in-bundle path | `…/Foo.app` | from plist |
| C. **Symlink** in `Foo.app/Contents/MacOS/` → bare file | **symlink path** | **bare target path** | **`…/Foo.app`** | from plist |
| D. Bare symlink → file in `Foo.app/Contents/MacOS/` | bare symlink path | in-bundle target | bare containing dir | nil |
| E. Bare file, `argv[0]` spoofed to in-bundle path | bare path | bare path | bare dir | nil |
| F. Bare file, `argv[0]="TotallyDifferentName"` | bare path | bare path | bare dir (`getprogname` also unaffected) | nil |
| G. Bare file + `DYLD_EXECUTABLE_PATH=<in-bundle path>` | bare path | bare path | bare dir | nil |
| H. Relative `./probe`, `PATH` lookup, `cwd` inside a `.app` | absolutised exec path in all cases | same | follows exec path, never cwd | — |
| I. Real file in `X.app/Contents/Resources/bin/` (Agent-20 inner binary) | that path | that path | `…/Contents/Resources/bin` (no bundle match) | nil |
| J. Exec name ≠ `CFBundleExecutable` (`…/MacOS/tl`, plist says `probe`) | `…/MacOS/tl` | `…/MacOS/tl` | `…/Foo.app` | from plist; `executablePath` keeps the real name |
| K. Hardlink in `Foo.app/Contents/MacOS/` → bare inode | link path | link path | `…/Foo.app` | from plist |
| L. Bare file + stray `Info.plist` in its directory | bare path | bare path | containing dir | **from stray plist** (§1.2 step 3) |
| M. Flat `Flat.app/probe` + `Flat.app/Info.plist` | flat path | flat path | `…/Flat.app` | from plist |
| N. `Foo.framework/Versions/A/probe` | framework path | framework path | `…/Versions/A`, resources under `Versions/A/Resources` | from `Versions/A/Resources/Info.plist` |

Cases C vs D are the proof that CFBundle keys off
`_NSGetExecutablePath` (exec'd path), not `_dyld_get_image_name(0)`
(canonical path) — and the reason a symlink staged exec (Route A) fixes
`NSBundle` but not dyld-name consumers. Cases E/F/G/H are the proof that
`argv[0]`, invented `DYLD_*` variables, relative/`PATH` invocation and
cwd are all non-levers. Any future change to this document should rerun
this matrix first; it is cheap to reconstruct (`clang -framework
Foundation`, a dozen exec shapes, one printout each).
