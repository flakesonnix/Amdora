# 25 — Info.plist Keys Affecting the First Window

> **Owner:** Agent 25/50 (`agents-app` series). **Scope:** the six
> `Info.plist` keys that can decide whether a programmatic (no-nib) macOS
> app launches at all, which application object it becomes, whether it is
> visible/activatable, and at what backing resolution and with what icon
> its first window appears: `NSPrincipalClass`, `NSMainNibFile`,
> `LSMinimumSystemVersion`, `NSHighResolutionCapable`, `LSUIElement`,
> `CFBundleIconFile`. Plus the minimal bundle-identity block without which
> none of them is ever read.
>
> **Thesis:** for a programmatic-window app a plist is mostly a list of
> *deliberate absences*. Two keys must be missing (`NSMainNibFile`,
> `LSUIElement`), one is defaulted (`NSPrincipalClass`), one is cosmetic
> (`CFBundleIconFile`), and only one — `LSMinimumSystemVersion` — can stop
> the process before `main()` even runs. The window itself is still
> created by code; no key creates it.

---

## 1. Verdict table

| Key | Type | Minimal programmatic value | Read when | Effect on the first window | If wrong |
|---|---|---|---|---|---|
| `NSPrincipalClass` | string | `NSApplication` (explicit; omitting it is equivalent) | `NSApplicationMain`, after exec | Selects the class of the singleton `NSApp`; everything else (delegate, event loop) hangs off it | Unknown name or non-`NSApplication` subclass → startup exception before any delegate callback; no window |
| `NSMainNibFile` | string | **absent** | `NSApplicationMain`, after `NSApp` exists | Absent = AppKit loads no nib, wires no File's Owner/delegate, pre-makes no window; code must do all three | Present but stale/missing nib → launch-breaking nib load failure, no reliable delegate; present and valid → a *nib* app, not a programmatic one |
| `LSMinimumSystemVersion` | string, dotted version | deployment target, e.g. `13.0` (example only — match your target) | LaunchServices, **before exec** | None directly; a too-high value means the process (and therefore the window) never starts | Too high → Finder/LaunchServices refuses launch with a "requires newer macOS" alert; too low → lies about API availability |
| `NSHighResolutionCapable` | boolean | `true` | Window creation / display assignment | Keeps the first window's backing store at the display's native scale (2× on Retina) instead of 1×-magnified | `false` (where honored) → blurry upscaled window; on modern SDKs omitting it defaults to capable |
| `LSUIElement` | boolean | **absent** (equivalently `false`) | LaunchServices (registration) + AppKit init | Absent/false keeps the app a regular foreground app: Dock icon, Cmd-Tab entry, `.regular` activation policy, windows can become key | `true` → accessory/agent app: no Dock icon, app never activates as foreground; window may order front *behind* the active app and never take key focus as users expect |
| `CFBundleIconFile` | string | `.icns` name **only if shipping an icon**, else omit | LaunchServices/registration | **None.** Dock/Finder/app-switcher icon only; it does not set any window's icon or proxy icon | Missing file → generic icon only; window appears normally |

Two of these six "failures" are pre-exec (LaunchServices refuses to run
the binary), two are at `NSApplicationMain` time (process starts, dies or
loses its delegate before a window can exist), and the last two only
change how the window *presents*. Debugging a missing window without
knowing which phase rejected you is how hours get lost — §9 is a triage
table built on exactly that split.

---

## 2. The launch pipeline to the first window

```
open / Finder / LaunchServices
  reads Contents/Info.plist (+ lsregister cache)
  checks: CFBundleExecutable exists?  LSMinimumSystemVersion ≤ this OS?
  registers: CFBundleIdentifier, LSUIElement policy, icon
      │  refusal here = no process at all (alert / lsopen error)
      ▼
exec Contents/MacOS/<CFBundleExecutable>
  dyld checks Mach-O slice + LC_BUILD_VERSION minos + signature
      │  refusal here = dyld error in log, no process
      ▼
main()  ──►  NSApplicationMain(argc, argv)          [main thread]
  1. NSPrincipalClass ─► [[<class> sharedApplication]]  == NSApp
  2. initial activationPolicy from LSUIElement
  3. NSMainNibFile present? ── load nib (delegate + prebuilt windows)
        absent? ── skip; delegate must already exist (see §3.2)
  4. applicationWillFinishLaunching: / applicationDidFinishLaunching:
        └─► code creates NSWindow, retains it, orders it front
  5. [NSApp run]  (event loop; window gets its backing scale from the
     display it lands on, gated by NSHighResolutionCapable)
```

Consequences worth internalising:

- **Editing the plist edits the *next* launch, not the running app.**
  LaunchServices caches bundle metadata in its registration database and
  AppKit caches `[[NSBundle mainBundle] infoDictionary]` in-process.
  After editing, re-launch via `open` (and if the app stubbornly shows
  old behaviour, `lsregister -f <path>.app` / relaunch Finder/Dock is
  the usual incantation) — don't expect a running process to notice.
- **Direct exec bypasses phase 1.** Running
  `MyApp.app/Contents/MacOS/MyApp` from a shell skips LaunchServices'
  `LSMinimumSystemVersion` gate and registration (icon, Dock policy),
  but AppKit still finds the bundle via the executable path, so
  `NSPrincipalClass` / `NSMainNibFile` / `NSHighResolutionCapable` are
  still honoured. Testing *only* by direct exec hides LS-phase bugs;
  test with `open` too (§10).
- **Unbundled exec loses the plist entirely.** A bare binary run outside
  a bundle gets the *defaults* for every key in §1 — which, for a
  programmatic app, happen to be the right ones. That is why plist bugs
  so often "only fail when packaged."

---

## 3. `NSPrincipalClass` — which class becomes `NSApp`

**Type:** string (Objective-C class name). **Minimal:** `NSApplication`.

- `NSApplicationMain` looks the name up in the main bundle's
  `principalClass` and sends `+sharedApplication` to it; the result is
  the one global application instance (`NSApp`) for the life of the
  process. Xcode's templates write `NSApplication` explicitly; if the
  key is absent the default is likewise `NSApplication` (the same class
  `NSBundle.principalClass` falls back to). For a minimal app, write it
  explicitly anyway: it costs one line and makes the choice *inspectable*
  (`plutil -extract`, §10) instead of implicit.
- **Custom subclass only when you mean it.** The value must name a class
  actually linked into the executable (or a loaded framework) that
  subclasses `NSApplication` and preserves singleton semantics —
  your subclass is the place for overriding `init`/`run` behaviour, not
  for ordinary app logic. Two classic mistakes:
  1. Naming the **delegate** class (`AppDelegate`) here. An
     `NSObject<NSApplicationDelegate>` is not an `NSApplication`;
     AppKit expects the principal class to vend the application object,
     and startup fails before any delegate message is sent.
  2. Naming a class that exists only in a framework you stopped linking,
     or a Swift type by its unmangled display name. Lookup is by ObjC
     runtime name; a miss is a startup exception, not a silent default,
     when the key is present-but-wrong. (Absent → default; present →
     must resolve. That asymmetry is the whole point of writing it
     deliberately.)
- It has **no effect on window geometry/style**. Its only window-relevant
  power is existential: wrong value, no `NSApp`, no delegate callbacks,
  no window — and the crash signature points at application startup,
  which misleads people into debugging window code that never ran.

---

## 4. `NSMainNibFile` — absent, on purpose

**Type:** string (nib base name, extension optional). **Minimal:**
**key absent** — and its modern sibling `NSMainStoryboardFile` absent
with it.

- When the key is present, `NSApplicationMain` loads that nib with
  `NSApp` as File's Owner *before* the event loop starts. That single
  act historically did three jobs at once: instantiate the
  `NSApplication` delegate (usually an outlet connection), build the
  main menu, and unarchive any windows the nib contains (shown if their
  "visible at launch" flag was set). A nib app's first window is
  therefore *designed in Interface Builder and merely unarchived* at
  launch.
- **Absent is a positive design statement, not an omission.** No nib is
  loaded, no delegate is connection-wired, no window pre-exists. The
  obligations move into code, and they are non-negotiable:
  1. **A delegate must be created and assigned before the run loop
     starts**, and something must retain it for the life of the app.
     With no nib there is no File's Owner to hold it. The canonical
     `main()` pattern creates the delegate, sets `NSApp.delegate`
     (the `NSApplication` delegate is weakly held — the local/property
     owning it must outlive `NSApplicationMain`), then calls
     `NSApplicationMain`. (Equivalently, a custom `NSPrincipalClass`
     subclass can install the delegate in its `init`.) Frameworks that
     synthesise `main()` for you (Swift `@main`-style entry points) do
     this wiring behind the scenes — the obligation is the same, just
     less visible.
  2. **The first window must be built, retained, and ordered front in
     code** — conventionally in `applicationDidFinishLaunching:`.
     Retain it (delegate property / window controller); an
     unretained `NSWindow` that gets released simply ceases to exist,
     which looks exactly like a plist bug and is not one (§8).
  3. **No `awakeFromNib` will ever fire for startup objects**, and the
     main menu must be built in code (or deliberately forgone) — the
     nib was also carrying the menu bar.
- **Failure shape of a stale key.** The most common packaging accident
  in nib-removal refactors is deleting the `.nib` from Resources while
  leaving `NSMainNibFile` (or the storyboard key) in the plist. AppKit
  then tries to load a nonexistent archive at startup: treat this as
  launch-breaking (console errors / abort before delegate wiring) rather
  than a graceful fallback to programmatic mode — there is no fallback.
  Conversely, leaving an orphan `.nib` *file* in Resources with no key
  pointing at it is harmless dead weight. The key is the switch; the
  file is inert without it.
- Note the asymmetry with §3: `NSPrincipalClass` absent defaults
  sensibly; `NSMainNibFile` absent is *required* for this app shape.
  Both are "missing key" states with opposite meanings. Check for them
  explicitly when auditing a bundle (§10), don't just eyeball the plist
  for what is present.

---

## 5. `LSMinimumSystemVersion` — the pre-exec gate

**Type:** string, dotted numeric version (`10.15`, `13.0`, `10.15.0` —
major[.minor[.patch]]). **Minimal:** equal to your deployment target.

- LaunchServices compares this against the running OS *before* `exec`.
  If the host is too old it refuses to launch and the user sees the
  system alert ("…requires a newer version of macOS") — no process, no
  log from your code, no window. This is the only key in this document
  whose failure happens entirely outside your binary.
- **It is a floor declaration, not the only floor.** dyld independently
  enforces the Mach-O's `LC_BUILD_VERSION`/`LC_VERSION_MIN_MACOSX`
  minimum at load time with its own (uglier) failure. Keep the two in
  agreement: the plist value is what LaunchServices/App Store use to
  *describe* compatibility; the Mach-O value is what actually gates
  loading. Setting the plist lower than the Mach-O floor does not make
  the app run on old systems; setting it higher than your real target
  throws away users for nothing.
- **Absent means very permissive** (documentation default `10.0.0`) —
  which is a lie by omission if your code calls newer APIs. The minimal
  correct move is to declare the actual deployment target and guard
  anything newer at runtime. (Per-architecture floors exist as
  `LSMinimumSystemVersionByArchitecture`, a dictionary keyed by arch;
  only reach for it when x86_64 and arm64 genuinely have different
  floors — it is not part of the minimal set.)
- For a *manual* (non-Xcode-template) bundle this key is also where
  "it launched on my machine" lies are born: the dev host is always new
  enough. If you ship one version floor, ship the true one.

---

## 6. `NSHighResolutionCapable` — backing resolution of the first window

**Type:** boolean. **Minimal:** `true`.

- Historical role (macOS 10.7/10.8 era): AppKit would only give windows
  a Retina-native backing store (scale factor 2× on a high-DPI display)
  to apps that opted in; non-opted apps got a 1× backing store magnified
  by WindowServer — visibly soft text and images. This key was that
  opt-in, and it is consulted when a window is first created (and as
  windows move between displays of different scale).
- **Modern reality:** apps built against a current SDK / deployment
  target are high-resolution capable by default, so omitting the key on
  a modern build changes nothing and writing `true` is a harmless,
  self-documenting no-op. Writing `false`, where honoured, remains an
  explicit opt-out to 1× — appropriate for a deliberate retro/compat
  look, wrong for a normal first window.
- Practical corollaries:
  - Toggling the key does nothing for an already-running process and
    nothing at runtime at all — it is read at window/display
    assignment time, not a live setting. (Per-view `contentsScale`
    layer overrides are a code-level tool; not a plist concern.)
  - If your hand-rolled drawing sizes bitmaps from
    `NSScreen.backingScaleFactor`, a `false` app gets 1 there and will
    *charge ahead and draw blurry at full window size* — self-consistent
    bug, no crash. Blurry-first-window reports with a `false`/legacy
    plist are this key (or a pre-10.7 deployment target), not a missing
    `@2x` asset.
- Verdict: include `true`, move on. It is the cheapest possible
  insurance for hand-assembled bundles whose SDK stamp says nothing.

---

## 7. `LSUIElement` — the "my window doesn't work" key

**Type:** boolean. **Minimal:** **absent** (= `false`).

- `true` declares an *agent/UI-element* app: no Dock icon, no presence
  in Cmd-Tab or Force Quit, and at process start AppKit sets
  `NSApp.activationPolicy` to `.accessory`. This is the right plist for
  menu-bar utilities and hidden helpers — copied into a windowed app
  (the usual way it gets there: basing the bundle on a helper's plist)
  it is devastating in a quiet way.
- What actually goes wrong with a first window:
  - The process **runs** — Dock icon absent makes this hard to notice;
    the user concludes "nothing launched."
  - Code runs, the `NSWindow` is created and even sent
    `makeKeyAndOrderFront:` — but an accessory app is not the active
    foreground app, so the window orders front *behind* other apps'
    windows and key focus behaviour bewilders everyone. The window
    code is fine; its *activation context* is not.
  - It can be rescued at runtime — `[NSApp setActivationPolicy:
    .regular]` (plus activating the app) before ordering the window
    front restores Dock presence — but needing a runtime rescue for a
    plist mistake is a smell. Minimal apps simply don't set the key.
- Read at two phases: LaunchServices uses it for registration/identity
  before exec; AppKit consumes it again at `NSApp` init (§2). Both
  effects are invisible from inside the process except through
  `activationPolicy` — when triaging "window behind everything,"
  logging `NSApp.activationPolicy` at first launch is the fastest
  confirmation available.
- Sibling trap: the code-level property is also named
  `activationPolicy` (`.regular`/`.accessory`/`.prohibited`). There is
  no second plist key to set for a regular app; absent `LSUIElement`
  *is* the regular-app declaration. Don't set both a boolean and a
  policy key and hope they agree.

---

## 8. `CFBundleIconFile` — present-looking, window-irrelevant

**Type:** string. **Minimal:** name of a shipped `.icns`, or omit.

- This key names the app icon file (extension optional; looked up in
  the bundle's main Resources directory — `Contents/Resources` in a
  macOS `.app`). LaunchServices/Finder/Dock use it for the bundle's
  icon everywhere the *application* is pictured: Finder, Dock, app
  switcher. It is a **legacy** way to specify the icon; current
  practice is an asset-catalog icon (`CFBundleIconName`) or the
  `CFBundleIcons` dictionary. For a hand-assembled bundle shipping a
  plain `.icns`, `CFBundleIconFile` remains the simple, supported
  spelling — just know it is the old spelling.
- **It cannot affect any window.** A window's title-bar/proxy icon
  comes from the window's represented file/URL, not from the app icon;
  Dock icon and window are independent registrations. Every
  "icon broken ⇒ window broken" inference is false in both directions:
  a missing/wrong `CFBundleIconFile` yields the generic system icon and
  a perfectly good window; a perfect icon accompanies a perfectly
  absent window (§4's unretained-window bug) just as easily.
- Minimal-app guidance: omit it during development (generic icon,
  zero downside), add it — pointing at a file you actually ship in
  `Contents/Resources`, ideally a multi-size `.icns` — when the bundle
  becomes distributable. If you use an asset catalog instead, use
  `CFBundleIconName` in preference and drop this key rather than
  setting both and wondering which one LaunchServices picked.

---

## 9. Minimal set for a programmatic-window app

### 9.1 The plist

Bundle identity first (LaunchServices needs *an* identity and an
executable before any window key is consulted), then the six keys of
this document at their minimal values. Annotations are XML comments —
real keys only count:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<!-- bundle identity (required to be a launchable .app) -->
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleExecutable</key>
	<string>MyApp</string>
	<key>CFBundleIdentifier</key>
	<string>com.example.myapp</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>MyApp</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>1.0</string>
	<key>CFBundleVersion</key>
	<string>1</string>

	<!-- the six window-relevant keys -->
	<key>CFBundleIconFile</key>
	<string>MyApp</string>
	<!-- ^ optional: ships MyApp.icns in Contents/Resources;
	     omit in dev (generic icon, window unaffected — §8) -->

	<key>LSMinimumSystemVersion</key>
	<string>13.0</string>
	<!-- ^ example only: your real deployment target (§5) -->

	<key>NSHighResolutionCapable</key>
	<true/>

	<key>NSPrincipalClass</key>
	<string>NSApplication</string>

	<!-- NSMainNibFile:        ABSENT — no nib, code owns the UI (§4) -->
	<!-- NSMainStoryboardFile: ABSENT — same reasoning               -->
	<!-- LSUIElement:          ABSENT — regular foreground app (§7)   -->
</dict>
</plist>
```

Minimality notes:

- `CFBundleIconFile` above shows the value *without* extension
  (`MyApp` → `MyApp.icns`) per spec; with-extension is also accepted.
- Everything between the identity block and the comments is the entire
  window-relevant surface. Anything else (`CFBundleDocumentTypes`,
  URL schemes, usage-description strings, entitlements…) is feature
  declaration for a real product, not first-window plumbing — add it
  when the feature exists.
- If you generate the plist from Xcode build settings instead of
  hand-writing it, the equivalents are `INFOPLIST_KEY_NSPrincipalClass`
  (default `NSApplication`), *empty* `INFOPLIST_KEY_NSMainNibFile` /
  `INFOPLIST_KEY_NSMainStoryboardFile`, `INFOPLIST_KEY_LSUIElement`
  unset, `INFOPLIST_KEY_NSHighResolutionCapable=YES`, and the
  deployment-target setting feeding `LSMinimumSystemVersion`. Same
  bytes at the end; two authoring routes.

### 9.2 The code the absences oblige

Removing `NSMainNibFile` (§4) transfers three jobs to `main()` and the
delegate. The canonical Objective-C shape (Swift entry-point attributes
hide the same wiring — the obligations don't change):

```objc
// main.m — programmatic variant: no nib, delegate created by hand
#import <Cocoa/Cocoa.h>

@interface AppDelegate : NSObject <NSApplicationDelegate>
@property (nonatomic, strong) NSWindow *window;   // retained (§4.2)
@end

@implementation AppDelegate
- (void)applicationDidFinishLaunching:(NSNotification *)note {
	// App is .regular (LSUIElement absent — §7), so this window can
	// become key; activate explicitly if launched from a terminal.
	self.window = [[NSWindow alloc]
		initWithContentRect:NSMakeRect(0, 0, 800, 600)
		styleMask:(NSWindowStyleMaskTitled |
		         NSWindowStyleMaskClosable |
		         NSWindowStyleMaskResizable)
		backing:NSBackingStoreBuffered defer:NO];
	self.window.title = @"MyApp";
	[self.window center];
	[self.window makeKeyAndOrderFront:nil];
}
@end

int main(int argc, const char *argv[]) {
	@autoreleasepool {
		AppDelegate *delegate = [[AppDelegate alloc] init];
		[NSApplication sharedApplication].delegate = delegate;
		// delegate is a strong local for the whole call: it (and the
		// window it retains) outlives NSApplicationMain's run loop.
		return NSApplicationMain(argc, argv);
	}
}
```

Failure-mode map for this skeleton: no delegate callback at all →
`NSPrincipalClass` (§3) or the delegate retention/assignment above;
window flashes and vanishes → retention (§4.2), not plist; window
behind others → `LSUIElement`/activation (§7); blurry → §6.

### 9.3 TranslationLayer footnote

These keys are *metadata interpreted by LaunchServices and AppKit*, not
window-creating machinery. Executing a guest binary directly (or under
the TranslationLayer broker design of agents 17/20) bypasses the
LaunchServices phase entirely, and the AppKit phase only happens if a
real (brokered) `NSApplicationMain` runs against a real bundle.
Honouring this plist in a translator therefore means *surfacing* the
keys' semantics — principal class, nib absence, activation policy,
scale capability — to the broker, never conjuring a window from the
plist alone. A bundle can be perfectly minimal and still have no window
until code (§9.2) creates one; absence of `NSMainNibFile` is a promise
that code will.

---

## 10. Triage: which key broke my first window?

| Symptom | Phase (§2) | Suspect key | Check |
|---|---|---|---|
| Finder alert / `open` error, process never appears in `ps` | LaunchServices | `LSMinimumSystemVersion` too high; `CFBundleExecutable` wrong | `plutil -p`, compare to `sw_vers`; Mach-O minos via `otool -l \| grep -A4 LC_BUILD_VERSION` |
| Immediate startup exception, no delegate callback | `NSApplicationMain` | `NSPrincipalClass` unresolvable / wrong class | `plutil -extract NSPrincipalClass raw …`; class linked & `NSApplication` subclass? |
| Console nib errors; menu/delegate missing; windowless run | `NSApplicationMain` | stale `NSMainNibFile` (or storyboard key) pointing at deleted nib | key present? file present in Resources? *Both* must be absent for §9.2 shape |
| Process runs, nothing visible, no Dock icon | registration + activation | `LSUIElement=true` (copied from a helper bundle) | log `NSApp.activationPolicy` at launch; expect `.regular` |
| Window exists but behind everything, never key on click-focus | activation | `LSUIElement` as above, or app never activated when launched from terminal | activate app in `applicationDidFinishLaunching:` |
| Window blurry on Retina display | window creation | `NSHighResolutionCapable=false` or ancient deployment target | `plutil -extract NSHighResolutionCapable raw …`; check `window.backingScaleFactor` |
| Generic app icon in Dock/Finder, window fine | registration | `CFBundleIconFile` missing/misnamed/not shipped | file in `Contents/Resources`? name matches (extension optional)? |
| Window created then immediately gone | (not plist) | unretained `NSWindow`/delegate | §9.2 retention; strongest property on delegate |
| Works exec'd from shell, broken via `open`/Finder (or reverse) | LaunchServices vs direct exec | any LS-phase key — direct exec skips it (§2) | test *both* launch routes; `lsregister -f` after plist edits |

---

## 11. Verification shell script

```sh
APP=MyApp.app
PLIST=$APP/Contents/Info.plist

plutil -lint "$PLIST"                                    # parses
plutil -p "$PLIST"                                       # whole effective dict

# the six keys — absence must be *confirmed*, not assumed (§4, §7)
for k in NSPrincipalClass NSMainNibFile NSMainStoryboardFile \
         LSMinimumSystemVersion NSHighResolutionCapable \
         LSUIElement CFBundleIconFile; do
  printf '%s: ' "$k"
  plutil -extract "$k" raw -o - "$PLIST" 2>/dev/null || echo '<absent>'
done

ls "$APP/Contents/Resources/"*.icns 2>/dev/null           # if CFBundleIconFile set
sw_vers                                                  # vs LSMinimumSystemVersion
open "$APP"                                              # the LaunchServices route
# direct-exec route (skips LS phase — compare behaviour, §2):
"$APP/Contents/MacOS/MyApp"
```

Pass criteria for the minimal programmatic bundle:
`NSPrincipalClass` = `NSApplication` (or absent), `NSMainNibFile` and
`NSMainStoryboardFile` absent, `LSUIElement` absent, `LSMinimumSystemVersion`
= deployment target, `NSHighResolutionCapable` = `true` (or absent on a
modern target), `CFBundleIconFile` absent-or-shipped — and, via `open`,
a regular (Dock-visible) app whose first window is the one §9.2 created,
at native backing scale, with the intended icon in the Dock.

---

## 12. Summary

- Keys act at distinct phases (§2): LaunchServices pre-exec gates
  (`LSMinimumSystemVersion`, `LSUIElement` registration,
  `CFBundleIconFile`), `NSApplicationMain` startup (`NSPrincipalClass`,
  `NSMainNibFile`), and window presentation (`NSHighResolutionCapable`,
  activation policy). Diagnose by phase before touching code.
- The minimal set is mostly absences: no `NSMainNibFile` (code owns the
  first window, §4/§9.2), no `LSUIElement` (regular app, §7), and a
  defaulted-or-explicit `NSPrincipalClass=NSApplication` (§3).
- `LSMinimumSystemVersion` is the only pre-exec kill switch — set it to
  the true deployment target and keep it consistent with the Mach-O
  floor (§5). `NSHighResolutionCapable=true` is cheap Retina insurance
  (§6). `CFBundleIconFile` never affects a window (§8) — settle it and
  stop blaming it.
- No plist creates a window. At best it selects the application object,
  declines to load a nib, permits the launch, and picks the pixels and
  the Dock picture. The first window is still §9.2's `NSWindow`, built in
  `applicationDidFinishLaunching:`, retained by the delegate the absent
  nib obliges you to create.
