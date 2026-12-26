# 26 — Menu Bar: App Menu, Apple Menu, and Quit (No Nib/Storyboard)

> **Owner:** Agent 26/50 (app wrapper). **Scope:** the top-of-screen menu bar
> for the native host `TranslationLayer.app` wrapper when it starts
> **programmatically — no `MainMenu.xib`, no storyboard, no nib at all**:
> what `NSApplication` gives you for free (almost nothing), what the code
> must build, the system Apple menu, the Quit item, and exactly what the
> verification screenshot must show. **Non-goals:** File/Edit/Window/Help
> menus, Touch Bar items, context menus, and guest (arm64) AppKit behaviour
> — guest GUI remains out of scope per `agents/17-frameworks-gui.md`; this
> menu belongs to the *host* wrapper only.

**Assumption (single line):** wrapper = one main window, Regular activation
policy, scope is the *app menu only*; if the window agent
later adds a Window menu, §6's allow-list already permits it.

---

## 1. TL;DR

| Question | Answer |
|---|---|
| Does a nib-less `NSApplication` get a usable app menu automatically? | **No.** No nib/storyboard ⇒ no template `MainMenu` is loaded, and AppKit does not synthesise About/Hide/Quit items for you. `NSApp.mainMenu` is `nil` until your code assigns one (§2). |
| Who provides the Apple menu? | **macOS, always.** It is the first item on the leading side of the menu bar, contains system-defined items, and apps cannot modify or remove it (Apple HIG). It appears whether or not you build an app menu. |
| Who provides the bold app-name menu (About…, Quit…)? | **Your code.** Build an `NSMenu`, put one `NSMenuItem` with that submenu first, assign it to `NSApp.mainMenu` before `run` (§3). |
| Quit item in one line | Title `Quit <AppName>`, action `@selector(terminate:)`, target `nil`, key equivalent `@"q"` (⌘Q rendered by AppKit), **last** item of the app menu, always enabled (§5). |
| PASS screenshot (closed bar) | `  <bold app name>` at top-left, wrapper frontmost (§6.2). |
| PASS screenshot (open app menu) | `About <AppName>` first … `Quit <AppName> ⌘Q` last (§6.3). |

---

## 2. What `NSApplication` does and does not give you without a nib

### 2.1 The two launch paths — neither leaves you a usable menu

| Path | What happens | Menu bar if you write no menu code |
|---|---|---|
| **A. Explicit bootstrap (recommended here):** `[NSApplication sharedApplication]`, set delegate, `[app run]` | `NSApplicationMain` is never called; its only menu-relevant job (loading the nib named by `NSMainNibFile`, or the storyboard named by `UIMainStoryboardFile`) is skipped because there is nothing to load. | `NSApp.mainMenu == nil`. Screenshot: Apple system menu only, **no bold app name, no About, no Quit**. The app looks menu-less/broken. |
| **B. Legacy `NSApplicationMain(argc, argv)` with no `NSMainNibFile`** | AppKit skips the (absent) nib, creates the app/delegate from `NSPrincipalClass`/storyboard wiring if any, then enters `run`. Some AppKit versions/paths auto-create a bare bold app-name placeholder. | At best: Apple glyph + a bold app-name title whose dropdown is **empty** (no About, no Quit reachable). Never a populated menu. Version/path-dependent — do not build acceptance on this screenshot (§6.1). |

Contrast with the paths that *do* supply a menu, neither of which we use:
an Interface Builder `MainMenu.xib`/storyboard (template supplies app/File/
Edit/Window/Help menus), or a SwiftUI `App` (the framework supplies standard
commands). In a pure code-only AppKit app, **the menu is your code's job**.

### 2.2 Timing rule (the usual bug)

`[NSApp run]` (and `NSApplicationMain`) does not return until termination.
Therefore:

- Build and assign `mainMenu` **before** `run`, or in
  `applicationWillFinishLaunching:` — *not* after `run` (unreachable) and
  preferably not only in `applicationDidFinishLaunching:` (works before a
  human clicks, but an immediate post-launch screenshot can race it and
  capture the §2.1-A empty bar).
- `NSApp` is `nil` before `sharedApplication`/`NSApplicationMain` creates
  it: messaging it early silently no-ops. Order in `main`:
  `sharedApplication` → set delegate → keep delegate alive for the whole
  `run` (hold it in `main`'s scope / an `strong` property) → build menu →
  `run`.
- Build the menu **once**. `mainMenu`, the first item's `submenu`, and each
  item retain their children; under ARC there is nothing to release.

### 2.3 Activation policy gate

All of the above presupposes `NSApplicationActivationPolicyRegular`. An
accessory/prohibited-policy (agent-less) app gets **no app menu bar at
all** in the screenshot regardless of menu code — only the system side and
other apps' extras. Regular is a prerequisite, owned by the activation
agent; the menubar screenshot doubles as its check.

---

## 3. Required construction (code)

### 3.1 Minimal bootstrap in `main` (Objective-C; wrapper is native host code)

```objc
int main(int argc, const char *argv[]) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        TLAppDelegate *delegate = [[TLAppDelegate alloc] init]; // kept alive by this scope
        app.delegate = delegate;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        app.mainMenu = [TLMenuBar buildMainMenu];               // §3.2, before run
        [app run];                                              // never returns until Quit
    }
    return 0;
}
```

If the inherited skeleton still calls `NSApplicationMain`, build the menu
in the delegate's `applicationWillFinishLaunching:` instead — same object
graph, same acceptance screenshots. Exactly **one** of these paths may own
the menu (§8, "two owners" failure).

### 3.2 `buildMainMenu` — the whole required menu

```objc
+ (NSMenu *)buildMainMenu
{
    NSBundle *bundle = [NSBundle mainBundle];
    NSString *appName = bundle.infoDictionary[@"CFBundleDisplayName"]
                     ?: bundle.infoDictionary[@"CFBundleName"]
                     ?: [[NSProcessInfo processInfo] processName];
    if (appName.length == 0) appName = @"TranslationLayer";

    NSMenu *mainMenu = [[NSMenu alloc] initWithTitle:@""];
    NSMenuItem *appMenuItem = [[NSMenuItem alloc] initWithTitle:appName
                                                         action:nil
                                                  keyEquivalent:@""];
    [mainMenu addItem:appMenuItem];                    // first (only required) top-level item

    NSMenu *appMenu = [[NSMenu alloc] initWithTitle:appName];
    appMenuItem.submenu = appMenu;                     // AppKit renders this item as the bold app name

    [appMenu addItemWithTitle:[NSString stringWithFormat:@"About %@", appName]
                       action:@selector(orderFrontStandardAboutPanel:)
                keyEquivalent:@""];
    [appMenu addItem:[NSMenuItem separatorItem]];

    // Settings… (⌘,) — add ONLY if a settings window exists (omit in v1
    // if there are no preferences; a dead menu item is a failed screenshot).
    // [appMenu addItemWithTitle:@"Settings…" action:@selector(showSettingsWindow:)
    //              keyEquivalent:@","];  [appMenu addItem:[NSMenuItem separatorItem]];

    [appMenu addItemWithTitle:[NSString stringWithFormat:@"Hide %@", appName]
                       action:@selector(hide:)
                keyEquivalent:@"h"];

    NSMenuItem *hideOthers = [[NSMenuItem alloc] initWithTitle:@"Hide Others"
                                                       action:@selector(hideOtherApplications:)
                                                keyEquivalent:@"h"];
    hideOthers.keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagOption; // ⌥⌘H
    [appMenu addItem:hideOthers];

    [appMenu addItemWithTitle:@"Show All"
                       action:@selector(unhideAllApplications:)
                keyEquivalent:@""];
    [appMenu addItem:[NSMenuItem separatorItem]];

    [appMenu addItemWithTitle:[NSString stringWithFormat:@"Quit %@", appName]
                       action:@selector(terminate:)
                keyEquivalent:@"q"];                   // ⌘Q — last item, always enabled
    return mainMenu;
}
```

Rules embedded above, each load-bearing:

| Rule | Why |
|---|---|
| App name from `CFBundleDisplayName` → `CFBundleName` → process name, fallback literal | Top-level title, About/Hide/Quit titles, and the screenshot assertion must all agree. Launched as `Contents/MacOS/TranslationLayer` the process name is the executable name — same string iff bundle keys match it. |
| First item's `submenu` = app menu | Without it the bold name renders but clicks dead (closed-bar screenshot *passes*, open-menu screenshot fails — §6.3). |
| Standard actions (`orderFrontStandardAboutPanel:`, `hide:`, `terminate:`, …) with **target `nil`** | `addItemWithTitle:action:keyEquivalent:` leaves target `nil`; AppKit routes up the responder chain to `NSApplication`. Pointing `target` at the delegate greys the item out unless the delegate implements the selector — never do this for standard items. |
| Separators: after About group, before Quit | Cosmetic but checked in §6.3; a separator is a line item, OCR/text extraction ignores it. |
| `@"q"` lowercase | AppKit supplies the ⌘ glyph and Command modifier. `@"Q"` = Shift-⌘Q (Log Out shortcut territory); embedding `"⌘Q"` in the title double-renders glyphs. |
| Submenu `initWithTitle:` is internal only | The displayed title is the bold app name; do **not** title it `@"Apple"` (legacy nib internal name — confuses accessibility-tree checkers, §4). |

Swift equivalent is a mechanical translation (`NSMenu()`,
`mainMenu.addItem(...)`, `NSApp.mainMenu = mainMenu`,
`#selector(NSApplication.terminate(_:))`); selectors/titles/key equivalents
above are the contract, language is not.

---

## 4. The Apple menu (system-owned — do not build it)

- The Apple menu is supplied by macOS/WindowServer for the frontmost app. Per
  the Human Interface Guidelines it is always the first item on the leading
  side, contains system-defined items, and **cannot be modified or removed
  by the app**. Your `mainMenu` contains only your app's menus; AppKit/the
  system prepends it.
- Typical contents (vary by macOS version, hardware, and managed-device
  policy — the screenshot must not hard-assert the full list):
  `About This Mac`, `System Settings…`, `App Store…`, `Recent Items ▸`,
  `Force Quit… ⌥⌘⎋`, `Sleep`, `Restart…`, `Shut Down…` (and cursorily
  `Lock Screen` / `Log Out <user>…` depending on version/configuration).
- **Two different "About"s — a classic checker bug:**
  `About This Mac` lives in the Apple menu and shows *system* info;
  `About <AppName>` lives in *your* app menu and shows your bundle's
  About panel (name/icon/`CFBundleShortVersionString`) via
  `orderFrontStandardAboutPanel:`. Asserting one against the other's menu
  fails a correct build.
- **Force Quit ≠ Quit.** Force Quit… (⌥⌘⎋, or Dock right-click ▸ Force
  Quit) kills a hung process via the system panel. It is the user's escape
  hatch, never a substitute for the app's own Quit item (§5): a build
  whose only exit is Force Quit has failed this spec.
- **Never fabricate an Apple menu.** Adding a first top-level item titled
  `Apple` (or with an Apple glyph) duplicating system items is wrong on
  modern macOS: at best ignored/duplicated, at worst your real app menu
  shifts right of two Apple menus in the screenshot. If a future feature
  genuinely needs an item in the system menu, that is a separate,
  explicitly-gated design — not v1.

---

## 5. The Quit item

| Aspect | Specification |
|---|---|
| Title | `Quit <AppName>` (e.g. `Quit TranslationLayer`) — no ellipsis (the command acts immediately), no ⌘ glyph in the string. |
| Action / target | `@selector(terminate:)`, target `nil` → routed to `NSApplication`. Never `exit`, never a delegate-targeted custom selector, never `[NSApp terminate:]` set as an explicit delegate action. |
| Key equivalent | `@"q"` ⇒ **⌘Q**, rendered right-aligned by AppKit. Works even with no key window / main window closed (the app itself is the target). |
| Position / state | **Last** item of the app menu, after a separator; **always enabled** — including while a guest run is in progress. Disabling Quit during a run traps the user in Force-Quit-only; veto/confirm logic belongs in the delegate (below), not in greying the item. |
| What it does | `terminate:` asks `NSApplication` to terminate: delegate `applicationShouldTerminate:` (default: proceed; a guest-cleanup veto returns `NSTerminateLater` and finishes async) → `NSApplicationWillTerminateNotification` → process exits. The menu item does **not** kill the guest child itself — the app-delegate/guest-session agent owns "confirm → stop guest → allow termination" in `applicationShouldTerminate:`. |
| Redundant paths that must agree | Dock icon right-click ▸ Quit and ⌘Q converge on the same `terminate:` path; if the menu item works, both work. |

Screenshot implication: greyed-out Quit in the expanded menu = action/target
bug (§3.2 target rule), not a cosmetic issue — treat as FAIL.

---

## 6. Screenshot specification (acceptance)

Preconditions for every capture: wrapper launched as a `.app` (or its exact
`Contents/MacOS/<exe>`), guest idle (no confirmation dialog pending), app
**frontmost/active** (its name bold in the menu bar, its window key), no
other app's menu bar showing. Menu-bar extras at the trailing/right side
(clock, Control Center, VPN…), menu-bar translucency, and notch/wallpaper
background are environment noise — never pixel-match them.

### 6.1 Negative fixture — "before" (what the bug looks like; capture once for the record, never as PASS)

| Launch path (§2.1) | Closed bar shows | Open-menu attempt |
|---|---|---|
| A: explicit `run`, no menu code | `` only (plus system extras right) — **no bold app name** | Nothing to click after the Apple glyph; no Quit reachable from the menu bar at all |
| B: `NSApplicationMain`, no nib | `` + bare bold app name (version-dependent) | Dropdown empty or missing About/Quit |

Assert only the invariant across paths: **"no `Quit <AppName> ⌘Q` item
reachable"** — do not assert exact pixels for the broken state.

### 6.2 PASS — closed menu bar

```
  TranslationLayer                                    [system extras… clock]
┌─────────────────────────────────────────────┐
│ TranslationLayer window …                     │
└─────────────────────────────────────────────┘
```

Checklist:

- [ ] Leftmost item is the Apple glyph (system menu) — present regardless of
      our code; its presence alone is **not** a pass.
- [ ] Second item is the **bold** app name (`TranslationLayer`, or the
      bundle display name the launch used — parameterise the checker, §3.2
      name rule).
- [ ] No File/Edit/other top-level menus in minimal scope. *Allow-listed
      exception:* a Window menu (or future feature menus) immediately after
      the app menu does not fail this spec; their absence does not either.
- [ ] The bar belongs to this app (bold name = frontmost app), not Finder.

### 6.3 PASS — expanded app menu (required; closed-bar alone is insufficient)

Click/tap the bold app name (or activate it via accessibility) and capture
immediately:

```
TranslationLayer
  About TranslationLayer
  ─────────────────────
  Hide TranslationLayer        ⌘H
  Hide Others                  ⌥⌘H
  Show All
  ─────────────────────
  Quit TranslationLayer        ⌘Q
```

Checklist: `About <AppName>` first; separator lines present (§3.2);
`Quit <AppName>` **last** with right-aligned `⌘Q`; every item enabled
(black, not grey). If a Settings… row exists it sits in its own group after
About with ⌘, — permitted, not required. Text/OCR extraction of a
screenshot may drop separators and key-equivalent glyphs; the checker
should assert on the accessibility tree where available and use the pixels
as the human-readable record.

### 6.4 PASS — expanded Apple menu (sanity only)

Click the Apple glyph: assert the menu opens, `About This Mac` appears near the top,
and `Force Quit…` is present. Do **not** assert the remaining middle items
or order beyond that (§4: OS/hardware/policy-dependent). This capture
proves the system menu survived our `mainMenu` assignment; it proves
nothing about our app menu.

### 6.5 Functional corroboration (beyond stills)

- [ ] Press **⌘Q** with no guest running → wrapper process terminates
      promptly (delegate default path, §5).
- [ ] Relaunch → §6.2/§6.3 screenshots reproduce identically (deterministic
      name, order, shortcut).
- [ ] Launch console/stderr shows no nib-load failure complaining about a
      missing main menu/nib (there is deliberately no nib to complain
      about; such a line means a stale storyboard/nib key — §7).

---

## 7. Bundle / Info.plist touchpoints

| Key / absence | Requirement |
|---|---|
| `CFBundleDisplayName` else `CFBundleName` | Set; §3.2 name rule reads it. Mismatch vs. executable name ⇒ screenshot name follows the plist — checker must read the plist, not assume. |
| `CFBundleShortVersionString` (+ `CFBundleVersion`) | Set; rendered by the standard About panel (§6.3 first item must not be dead). |
| `LSUIElement` | Absent/`false` (Regular policy twin; §2.3). |
| `NSMainNibFile`, `UIMainStoryboardFile` | **Absent** — the premise of this spec. Presence reintroduces a nib the code path doesn't own (§8). |
| `NSPrincipalClass` | `NSApplication` (default) — only load-bearing on the legacy `NSApplicationMain` path; harmless if present on the explicit path. |
| `MainMenu.nib`/storyboard in Resources | Absent. Presence is a packaging failure even if the screenshot happens to pass. |

---

## 8. Failure modes (how each breaks the screenshot)

| Bug | Closed bar (§6.2) | Expanded menu (§6.3) / function |
|---|---|---|
| `mainMenu` assigned after `[app run]` | FAIL — §2.1-A empty bar (unreachable code) | No menu to expand |
| Menu built only in `applicationDidFinishLaunching:`, screenshot taken instantly | FLAKY — race with §2.1-A bar | Usually passes for a human; still a spec violation (§2.2) |
| First item without `submenu` | Passes (bold name renders) | FAIL — click does nothing; no Quit |
| Quit/About targeted at delegate instead of `nil` | Passes | FAIL — items greyed out (§5) |
| Quit key equivalent `@"Q"` or title containing `⌘Q` | Passes | FAIL — wrong glyph cluster / Shift-⌘Q; title-text assertion fails |
| Fabricated `Apple`-titled first menu | FAIL — duplicated/shifted leading menus (§4) | FAIL — accessibility titles mismatch |
| `NSApplicationActivationPolicyAccessory` | FAIL — no app menu bar at all (§2.3) | FAIL — nothing to expand |
| App↔menu name mismatch (hardcoded template name, stale plist) | FAIL — bold title ≠ expected `TranslationLayer` | FAIL — About/Hide/Quit carry the wrong name (§3.2) |
| **Two owners:** storyboard/`MainMenu.xib` later added *and* code assigns `mainMenu` | Unpredictable — nib load order wins/loses by path | FAIL — one owner's items silently vanish; pick exactly one source of truth (§7) |
| Quit disabled while guest runs | Passes | FAIL — user trapped to Force Quit (§5) |

---

## 9. Out of scope / follow-ups

- File, Edit (text-field Undo/Cut/Copy/Paste/Select All), Window
  (Minimize/Zoom/Bring All to Front), Help, and Services menus: later
  agents, each additive after the app menu; §6.2's allow-list pre-admits
  them. Adding any of them empty/dead fails §6.3-style expanded captures
  for that menu.
- Localisation of titles (`NSLocalizedString`), Touch Bar, and per-window
  menus: not v1.
- Guest-process termination choreography behind `terminate:`:
  app-delegate agent's `applicationShouldTerminate:` contract (§5) — the
  menubar's obligation ends at "Quit item present, enabled, ⌘Q, last".

## References

- Apple Developer Documentation — `NSApplication.mainMenu`
  (developer.apple.com/documentation/appkit/nsapplication/mainmenu):
  assign/reading the app's menu bar; `nil` until assigned in a nib-less app.
- Apple Human Interface Guidelines — "The menu bar"
  (developer.apple.com/design/human-interface-guidelines/the-menu-bar):
  `YourAppName` first among app menus; the Apple menu always leads, is
  system-defined, and cannot be modified or removed by apps.
- Companion specs: `agents/17-frameworks-gui.md` (why guest GUI is out of
  scope; this menu is host-wrapper-only), activation-policy and
  app-delegate agents in this series (§2.3, §5 touchpoints).
