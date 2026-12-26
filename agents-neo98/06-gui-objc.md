# Neo98 macOS GUI / ObjC layer — agent 06 (tl compatibility audit)

Scope: READ-ONLY audit of `/tmp/neo98` (untouched; scratch in `/tmp/neo98-a06`, anchor
inventory in `/tmp/neo98-a06/inventory.txt`). tl side read from
`TranslationLayer/src/hostcall.c`, `src/loader.c`, `src/host_call.s`, `apps/MiniApp/main.m`,
`agents-app/08-imp-trampoline.md` (host→guest IMP design, **not implemented**) and
`agents-app/22-blocks.md` (guest-block design, **design only**). Agent 01's empirical
release-binary run (`agents-neo98/01-release-dmg.md` §8) is cited where it corroborates.

## Verdict (up front)

Neo98 has **no AppDelegate-driven main window**. Entry is plain C++ `main`
(`tools/neo98_host.cpp:1684`); the emulated screen is an **SDL window**, and AppKit is a
sidecar (menu bar, setup/state/settings windows, seamless per-guest windows, pasteboard,
modal panels/alerts). tl today can do exactly one of the GUI mechanisms Neo98 uses —
**guest code messaging host-class objects** (canonical SEL + signature marshaling,
`hostcall.c:266-372`; proven by MiniApp and by agent 01's run reaching host `NSAlert`).

Everything that makes Neo98's own windows *work* past creation is missing:

- **Guest-defined ObjC classes**: messages *to* them return `nil` (`hostcall.c:278-282`,
  receiver `isa` inside guest regions). Neo98 defines ~17 such classes in the main binary
  (agent 01 counted `__objc_classlist` ≈17; inventory in §5); `[NEO98Assistant new]`,
  `[NEO98MenuTarget new]`, `[[NEO98GuestView alloc]…]`
  all yield `nil`, and callers then dereference ivars of `nil` in guest code.
- **Host→guest callbacks** (delegates, target/action, subclass overrides, observers,
  formatters, data sources): no proxy-class registration and no IMP trampolines
  (08 §1.1, §2–§5). Host libobjc would read guest `class_t`/arm64 IMPs as x86_64 → crash,
  not `nil` — a different failure path from the one above.
- **Blocks passed to libdispatch/AppKit/Metal**: `hostcall.c` has **no** dispatch sentinels —
  `dispatch_async` and friends fall through the generic blind forward (`hostcall.c:714-733`),
  `_Block_copy` included. Host code invokes the guest arm64 `invoke` as x86_64 → crash
  (22 §2, §4.2).
- **SDL itself**: blocked before any of the above matters — agent 01 empirically reached an
  SDL error `NSAlert runModal` and hung there, because tl doesn't intercept guest `dlopen`
  and the host dlopen of arm64 `libSDL3.dylib` fails (01 §8).

**First window, depending on launch path** (§3): fresh machine → the "Set up Neo98"
assistant window (`tools/host_setup.mm:327`, shown `:911`, `[NSApp run]` `:922`);
configured machine / dev run → the SDL window (created hidden `tools/neo98_host.cpp:2257`,
shown `:3056`). Under tl today neither is shown (§3.3); §7 tiers what tl needs, in order.

---

## 1. Where the macOS host app lives

| Piece | Anchor |
|---|---|
| Bundle builder (Info.plist, bundled SDL2→SDL3, dock helper, entitlements) | `tools/mac_app.py:11-30,225-234,354-389,441-531`; `NSPrincipalClass=NSApplication` `mac_app.py:365` |
| Build/link of the macOS host (which `.mm` files, `-fobjc-arc`, frameworks) | `tools/native_app.py:252-293` (Metal, menu objects), `:655-799` (`build_host`), `:912-925` (dock helper) |
| Entry `main()` (C++, no `NSApplicationMain` anywhere in `tools/`+`src/`) | `tools/neo98_host.cpp:1684` |
| App-mode fork: no machine → setup assistant, then `execv` restart | `neo98_host.cpp:1792-1817` (`HostSetup::RunAssistant` at `:1798`) |
| Finder-launch probe (only `ppid==1` + bundle + screen, `neo98_host.cpp:1049-1085`) | `HostMenu::LaunchWatch` `:1056`, `HostGameMenu::InstallService` `:1061` |

Build facts that matter for tl (from `tools/native_app.py`):

- The release binary is arm64 (agent 01 §2); `.mm` files compile with **`-fobjc-arc`**
  (`native_app.py:259,289`), so ARC runtime calls (`objc_storeStrong`, weak refs in
  `host_setup.mm:337,641,677`) are guest imports forwarded generically — fine for host
  objects, meaningless for guest objects (which are `nil` anyway, §5.1).
- Linked sidecar objects (`host_menu_objects`, `native_app.py:281-293`):
  `host_menu.mm`, `host_setup.mm`, `host_seamless.mm`, `host_scroll_watch.mm`,
  `host_dock.mm`, `host_pasteboard.mm`, `host_game_menu.mm`, `host_state_window.mm`,
  `host_devices/macos.mm`, `host_microphone_mac.mm` (+ optional media capture/picture),
  frameworks AppKit/QuartzCore/UniformTypeIdentifiers/CoreWLAN/CoreLocation/IOKit/
  AVFoundation/CoreMedia/CoreVideo. Metal backend separate (`host_metal.mm`, `:259-263`).
- SDL is **sdl2-compat over SDL3**: the bundle ships `libSDL2-2.0.0.dylib` (shim) +
  `libSDL3.dylib`, the shim `dlopen`s SDL3 at `@loader_path` (`mac_app.py:225-234`).
  This is the empirically first wall under tl (§3.3).
- There is **no `objc_getClass("NSWindow")` (or any `NSClassFromString`) in Neo98's own
  source** (grep: zero hits). Host classes are referenced the compiled way — via
  `__objc_classrefs` (`_OBJC_CLASS_$_NSWindow` etc.), which tl's loader binds to real host
  classes through chained-import resolution (`loader.c:185` →
  `hostcall.c:resolve_symbol` `:89-99`). That mechanism works today (MiniApp; agent 01
  run2 `sharedApplication`/`NSAlert` trace). The one runtime class-building call is
  `class_addMethod` on SDL's delegate (`host_menu.mm:604-605`) — see matrix row 21.

## 2. Entry, runloops, and event loops — there are four different ones

1. **Normal (configured machine) — SDL poll loop, never `[NSApp run]`.**
   `while (running)` at `neo98_host.cpp:4972`: pump the Win98 guest for a 12 ms slice
   (`a->Pump()`, `:4985-4995`), `serve_menu()` (`:4264`, whose `HostMenu::Pump()` is a
   no-op unless Neo98 created `NSApp` itself, `host_menu.mm:746-758`), drain
   `SDL_PollEvent` (`neo98_host.cpp:5938`), present (`:6629-6800`), `SDL_Delay` when idle
   (`:6884-6886`). AppKit events (incl. menu tracking) reach SDL because the **host**
   Cocoa backend pumps `NSApp` inside `SDL_PumpEvents`/`SDL_PollEvent` — if SDL is host
   code. Neo98 never calls `[NSApp run]` on this path.
2. **Setup assistant — real `[NSApp run]`.** `host_setup.mm:922`, stopped via
   `[NSApp stop:nil]` + a posted dummy event (`:822-838`). Its delegate is the guest
   `NEO98Assistant` (`NSApp.delegate = assistant`, `:907`).
3. **Launch-event waits — manual `nextEvent` pumps.** `HostMenu::LaunchWait`
   (`host_menu.mm:418-468`): own-application branch pumps `nextEventMatchingMask:`/
   `sendEvent:` (`:440-445`), SDL branch just `SDL_PumpEvents()` (`:449`).
   `HostMenu::LaunchDocuments` (`:797-831`) sets a guest delegate + `finishLaunching`
   (`:803-807`) and hand-pumps for 0.7 s (`:813-818`). Only used on the second-start
   handoff path (`neo98_host.cpp:1378-1379`).
4. **Dock helper — own process, `[app run]` + dispatch source.** Separate executable
   `tools/host_dock_helper.mm` (built `native_app.py:912-925`, spawned by
   `posix_spawn` in `host_dock.mm:283-305`): delegate `NEO98DockHelper` (`:64-100`),
   `dispatch_source` on fd 3 with a block handler (`:127-136`), `[app run]` (`:158`).

Modal loops (`NSAlert`/`NSOpenPanel runModal`) are nested host runloops inside a single
guest→host message — mechanically fine under tl (agent 01 reached `runModal`).

## 3. The first window

### 3.1 Fresh machine (no `~/Neo98` drive C: with `.neo98-setup.json`) — the assistant

Path: `main` app-mode (`host_settings.h:408` AppMode) → `HostSettings::Ready` false →
`HostSetup::RunAssistant(settings)` (`neo98_host.cpp:1798`) → **before any SDL call,
before `SDL_Init`**. Inside (`host_setup.mm:881-938`):

- `[NSApplication sharedApplication]`, activation policy (`:886-888`), assistant menu bar
  (`AssistantMenu()` `:255-273`, host `NSMenu` only — no window).
- `NEO98Assistant` created and built (`:890,906`); **`build:` (`:324-411`) creates the
  first Neo98 `NSWindow`** — `[[NSWindow alloc] initWithContentRect:…]` (`:327-331`,
  title "Set up Neo98" `:332`), `window.delegate = self` (`:333`), content view a
  **guest subclass** `NEO98DropView : NSView` (`:278-294`, alloc `:335`), labels/fields/
  buttons added (`:352-407`), `[window center]` (`:410`).
- `[window makeKeyAndOrderFront:nil]` (`:911`), `dispatch_async(main_queue, ^{…runScript…})`
  (`:917-921`), `[NSApp run]` (`:922`); on success the process `execv`s itself
  (`neo98_host.cpp:1814-1815`) and only then reaches the SDL path.

So on a truly fresh Intel host this is the first window tl must show, and it is *not* SDL:
host `NSWindow` creation is the only tl-working step in it. `build:` is a message **to a
guest object** (`[assistant build:…]`) → `nil` today (`hostcall.c:279-282`); the window
ivar is never set, `NEO98DropView` alloc also `nil`s, and the next line that reads
`assistant->window` (`:911`) dereferences a `nil` ivar base in guest code. Even if those
messages executed, `dispatch_async` to the main queue (`:917`) is a guest block blindly
handed to host libdispatch → arm64 `invoke` executed as x86_64 when the runloop drains it.

### 3.2 Configured machine / dev run (`neo98-host EXE FONT`) — the SDL window

Path: `StartVideo()` → `SDL_Init(SDL_INIT_VIDEO)` (`neo98_host.cpp:971`, called `:2162`;
also earlier only on the Finder probe `:1059` and game-machine ask `:1117`) — SDL's Cocoa
backend creates `NSApplication` + its own delegate. Then, still before any window:
`HostMetal::Install()` (`:2208`, offscreen backend, §4.3; failure is graceful, §5 row 19),
then:

- **`SDL_CreateWindow(…, 800*scale, 600*scale, SDL_WINDOW_HIDDEN|…)` — `neo98_host.cpp:2257-2259`**
  (title `"Neo98 - Windows 98 on ARM64"`, `:2255`). Creation is immediate (native
  `NSWindow` exists, hidden); `SDL_CreateRenderer` (accelerated|vsync) `:2262-2263` and
  the streaming texture `:2267` follow.
- `HostMenu::Install()` (`:2336`, `host_menu.mm:470-609`) builds the menu bar
  (`setMainMenu:` `:595`, `windowsMenu` `:587`) and `HostSeamless::WatchScroll()` (`:2337`,
  a block-based `NSEvent` monitor, §5 row 10) — all *after* window creation, *before* it shows.
- **`SDL_ShowWindow(window)` at `neo98_host.cpp:3056`** (right after the first
  `serve_seamless(false, …)` sync-up, `:3054`) — first *visible* window. First frame
  content arrives via `SDL_UpdateTexture`/`SDL_RenderPresent` in the loop (`:6629`,`:6800`).

Seeded caveat: Finder launch with no machine inserts the probe (§2.3) *before* the
assistant: `NEO98LaunchWatch` observer (`host_menu.mm:362-393`, registered `:411-414`) and
`NEO98GameService` as `NSApp.servicesProvider` (`host_game_menu.mm:122-140,234-251`) are
guest objects the host messages during launch — the earliest host→guest callbacks in that
path, before any window exists.

### 3.3 What actually happens under tl today (empirical)

Agent 01 ran the release binary under tl (`01-release-dmg.md:313-354`): loader binds
everything (guest SDL2 shim included), guest code runs into SDL startup, sdl2-compat's
runtime `dlopen` of arm64 `libSDL3.dylib` goes to the **host** dlopen (tl intercepts
`dlsym`, `hostcall.c:696`, not `dlopen`) and fails on architecture, and execution ends
inside SDL's own error path — host `NSApplication` setup succeeds, an `NSAlert` is
allocated and `runModal` blocks forever. **No Neo98 window, no SDL window** (01 §8; the
exact alert text is inferred there as SDL3-load failure). Read with the launch-path
caveat: that run evidently took the SDL-first route; a no-machine run would instead die
in the assistant (§3.1) before SDL is touched. Either way: no Neo98 window today.

## 4. How the screen is presented

### 4.1 Default: SDL texture (the Win98 framebuffer)

Frame pixels come from the USER/*guest* side (`User::Pixels()` / console pixels,
`neo98_host.cpp:130-140`); each loop turn: `SDL_UpdateTexture(texture, nullptr, pixels,
frame_w*4)` (`:6629-6631`), optional Glide overlay texture (`:6646-6661`), scaled
`SDL_RenderCopy` nearest/linear (`:6665-6690`), `SDL_RenderPresent` (`:6800`).
Renderer is `SDL_RENDERER_ACCELERATED|PRESENTVSYNC` (`:2262`) — under sdl2-compat/SDL3
that is Metal-backed inside SDL's own Cocoa view, but Neo98 never touches a `CAMetalLayer`
itself (cf. the comment at `host_seamless.mm:268-270`).

### 4.2 Seamless mode (`--seamless` / View menu): one `NSWindow` per guest window

`HostSeamless::Present` (`host_seamless.mm:401-556`, called `neo98_host.cpp:6496`):
per guest window it lazily creates **`NEO98GuestWindow : NSWindow`** (`:137-173`,
alloc `:444-447`) with a **`NEO98GuestView : NSView`** content view (`:175-254`,
alloc `:458`) whose **layer contents are a `CGImage`** built from the guest pixels
(`:499-504`) — plain `CALayer` + `CGImage`, *not* Metal. The SDL window becomes a
transparent anchor (native window obtained via `SDL_GetWindowWMInfo` cocoa subsystem,
`:260-267`; transparency `:282-301`). Mouse/tracking/`scrollWheel:` overrides on the
guest view (`:184-254`) feed a C++ queue (`PushMouse` `:27-44`). Pointer-trail windows
(`:635-652`) are plain host `NSWindow`s. All of this is post-first-window functionality.

### 4.3 Metal backend: offscreen D3D rasterizer, not presentation

`tools/host_metal.mm` implements the Direct3D HAL behind `src/gpu_backend.h`:
`MTLCreateSystemDefaultDevice()` (C function), `[device newCommandQueue]`,
`[device newLibraryWithSource:…]` etc. (`host_metal.mm:1046-1077`), against **offscreen**
surfaces; results reach the screen through the SDL texture path after `Flush()`
(`neo98_host.cpp:4998`). `HostMetal::Install()` (`host_metal.mm:2766-2781`) returns
`nullptr` on any failure (incl. `NEO98_NO_DIRECT3D`), so Metal is not on the critical
path to a first window — except one async guest block: `[buffer addCompletedHandler:…]`
(`host_metal.mm:1637`), which host Metal invokes on its completion queue at first flush.

### 4.4 Other windows (all later than the first)

Settings window (`host_setup.mm:1045-1069`, guest target `NEO98Preferences` `:948-1006`),
saved-state window (`host_state_window.mm:467-478`, controller is
dataSource/delegate `:390`, plus subclasses `NEO98StateCell:NSTableCellView :203`,
`NEO98StateTable:NSTableView :362`, `NEO98StateGround:NSView :380`), alerts/panels
throughout `host_menu.mm`/`host_game_menu.mm`. Every one follows the same pattern:
host-class window shell (tl-OK) + guest controller/subclass (tl-missing).

## 5. Compatibility matrix (tl today)

tl mechanisms referenced: **msgsend bridge** = `try_msgsend` (`hostcall.c:266-372`,
canonical SEL `:270-275`, signature marshal `:299-362`, guest-object `nil` `:278-282`);
**generic C call** = blind GP forward (`hostcall.c:714-733`); **08** = IMP-trampoline
design (proxy classes §1.1/§2, stubs §3–§4, nested run §5, object/SEL translation §6.5,
dynamic hooks §2.3); **22** = blocks design (prereqs §4, guest copy §5, host mirror §6-7,
catalog §9).

| # | Mechanism | Neo98 anchor | tl today | Verdict |
|---|---|---|---|---|
| 1 | Host-class instantiation via classrefs (`NSWindow`/`NSMenu`/`NSAlert`/`NSTextField`/`NSOpenPanel` alloc+init, factories, literals) | everywhere, e.g. `host_setup.mm:327`, `host_menu.mm:488` | Loader binds `_OBJC_CLASS_$_X` to host classes (`loader.c:185`, `hostcall.c:89-99`); MiniApp-proven; agent01 trace | **Works** (subject to row 8) |
| 2 | Guest→host-object messages (setters, `setMainMenu:`, `makeKeyAndOrderFront:`, `finishLaunching`, `runModal`, `nextEvent…`/`sendEvent:`) | `host_menu.mm:595,777,440-445`; `host_setup.mm:911` | Canonical SEL from guest string (`hostcall.c:271-275`), signature-driven GP/FP/struct marshal; nil-receiver short-circuit `:277` | **Works** for tested shapes |
| 3 | Explicit `objc_getClass("NSWindow")` / `NSClassFromString` | **absent** in Neo98 source (grep 0); only `NSSelectorFromString`+`performSelector:` on `NSCursor` (`host_seamless.mm:57-66`, in `@try`) | Generic C forward would resolve host libobjc symbols; N/A here. `@try/@catch` exception conversion: none (08 §9) | N/A / minor |
| 4 | Guest-class instantiation & guest→guest messages (`[X new]`, `[[X alloc] init…]`, `[super init]`, synthesized-property access) | `host_menu.mm:487,803,409`; `host_setup.mm:890,335`; `host_seamless.mm:444,458`; `host_dock_helper.mm:113` | Receiver/`isa` in guest regions → **`nil`** (`hostcall.c:279-282`); callers then deref nil ivars in guest code | **Fail (silent nil → guest crash)** |
| 5 | Host→guest delegate callbacks (`NSApp.delegate`, `window.delegate`, `servicesProvider`, `NSNotificationCenter addObserver:selector:`, table/textfield delegates, `NSFormatter` subclass) | `host_setup.mm:907,805,817`; `host_menu.mm:804,411-414`; `host_game_menu.mm:245`; `host_state_window.mm:472,502`; `host_product_key.h:7-10` | No proxy registration (08 §1.1–2), no IMP trampoline (08 §3–5): host libobjc executes guest metadata/IMP bytes as x86_64 | **Fail (crash on callback)** |
| 6 | Target/action (`choose:`, `install:`, `cancel:`, …) | `host_menu.mm:236-238`; `host_setup.mm:358,401-405` | Target is a guest object → `nil` by row 4 (menu items get `target=nil`); a real target would hit row 5 | **Fail: menus/buttons dead** |
| 7 | Guest subclass overrides called by host superclass (`canBecomeKeyWindow`, `becomeMainWindow`, `mouseDown:`/`scrollWheel:`, `drawRect:`, `keyDown:`, `draggingEntered:`, `isFlipped`) | `host_seamless.mm:150-254`; `host_state_window.mm:208,365,383`; `host_setup.mm:282-294` | Same as row 5 (object `isa` → guest metadata host runtime cannot read) | **Fail** |
| 8 | Struct-by-value args/returns guest→host | `initWithContentRect:` (NSRect 32 B) works (MiniApp); `setContentSize:` NSSize (`host_setup.mm:431`); `frame`/`contentRectForFrameRect:` NSRect returns (`host_seamless.mm:393,408`); `hotSpot` NSPoint (`:629`) | Args: >16 B via stack copy (`hostcall.c:342-344`) OK; ≤16 B HFA packed into **one** xmm (`:320-326`) vs SysV per-eightbyte xmm0/xmm1. Returns: only xmm0 captured (`host_call.s:99`), ≤16 B copied whole to v0 (`hostcall.c:369`), >16 B NSRect: **no sret supplied** (stret only when guest ABI emits it, `:267,310`) and nothing copied back (`:364-370`) | **Partial→Fail** for NSSize/NSPoint/NSRect returns (code-derived, untested on device) |
| 9 | Blocks → libdispatch (`dispatch_async/sync/after`, source handlers) | `host_setup.mm:344,681,686,917`; `host_dock_helper.mm:127-155`; `host_devices/macos.mm:116,225,305` | No interception; generic blind forward (`hostcall.c:714-733`); `_Block_copy/_Block_release` likewise. 22 §2, §4.2, §9.1 | **Fail (crash at invoke)** — main-queue blocks fire inside `[NSApp run]`/SDL pump |
| 10 | Blocks → AppKit/Foundation/Metal APIs (`addObserverForName:usingBlock:`, local-monitor handler, `NSTimer…block:`, `readabilityHandler`/`terminationHandler`, `completionHandler:`, `enumerate…UsingBlock:`, `performAsCurrentDrawingAppearance:`, `addCompletedHandler:`) | `host_menu.mm:599-602`; `host_scroll_watch.mm:17`; `host_setup.mm:642,678,685,158`; `host_state_window.mm:674,1023`; `host_metal.mm:1637`; `host_microphone_mac.mm:38` | Same blind forward; per-API signature records unimplemented (22 §7.3, §9.4). Nearest fuse: scroll monitor installed at `neo98_host.cpp:2337` → first trackpad scroll | **Fail at invoke** (some sync, some async/runloop) |
| 11 | Block stored in guest view property, invoked guest-side (`view.dropped`, `performDragOperation:` calls it) | `host_setup.mm:279,338,292` | Guest→guest block call would run in-interpreter, but entry is host→guest `performDragOperation:` (row 5/7) | **Fail (via row 5)** |
| 12 | `[NSApplication run]` runloop | `host_setup.mm:922`; `host_dock_helper.mm:158` | Host call entered natively via msgsend bridge (MiniApp `[app run]` works with zero guest callbacks); any delegate/action/block firing inside needs nested reentry (08 §5/§8, 22 §4.3) — unimplemented | **Works host-only; fails for assistant/dock-helper** |
| 13 | SDL poll loop as the event loop | `neo98_host.cpp:5938` (`SDL_PollEvent`), `:449,1068` (`SDL_PumpEvents`/`PeepEvents`) | AppKit pumping happens inside SDL; depends entirely on row 14 | **Blocked by row 14** |
| 14 | SDL2-compat → SDL3 runtime `dlopen` | `mac_app.py:225-234`; `StartVideo` `neo98_host.cpp:971` | tl forwards guest `dlopen` to host dlopen (no intercept; only `dlsym` at `hostcall.c:696`) → arm64 dylib rejected; agent01 empirical hang in SDL's `NSAlert` | **Fail — first wall today** |
| 15 | Menu-bar construction (`NSMenu`/`NSMenuItem` tree, `setMainMenu:`) | `host_menu.mm:488-595`; `host_game_menu.mm:207-232` | Host classes only (row 1/2); all items' target `nil` (row 6); `NSMenuDelegate` is guest (`host_game_menu.mm:50,225`) → row 5 on open | **Displays; actions fail** |
| 16 | Modal panels/alerts (`NSOpenPanel`/`NSAlert runModal`) | `host_menu.mm:52-61,851-855,902-910`; `host_setup.mm:518-526,572-579` | Host classes + nested host modal loop inside one msgsend; agent01 reached `runModal` | **Works mechanically** |
| 17 | SDL C API presentation (`SDL_CreateWindow/Renderer/Texture/UpdateTexture/RenderCopy/RenderPresent/PollEvent`) | `neo98_host.cpp:2257-2267,6629,6690,6800` | Plain GP/pointer C calls → generic forward (`hostcall.c:714-733`); structs (`SDL_Event`, `SDL_Rect`, `SDL_SysWMinfo`) by pointer into identity-mapped guest memory. **Requires host SDL** (row 14 fix b) | **Works iff host-substituted SDL** |
| 18 | Seamless presentation (guest `NSWindow`/`NSView` subclasses, layer `CGImage`, mouse overrides) | `host_seamless.mm:137-254,401-556` | Rows 4+5+7+8 combined | **Fail** |
| 19 | Metal offscreen backend (`MTLCreateSystemDefaultDevice`, `newLibraryWithSource:…error:`) | `host_metal.mm:1048-1077,2766-2781` | C factory + host protocol-object messages via bridge; `NSError**` out-param is identity pointer; failure → `nullptr` backend (graceful) | **Plausibly works / graceful**; completed-handler block = row 10 |
| 20 | Pasteboard (pure host-class messages) / dock helper (separate process) | `host_pasteboard.mm:127-236`; `host_dock.mm:294` (`posix_spawn`), `host_dock_helper.mm:102-161` | Pasteboard: rows 1–2. Helper: guest `posix_spawn`/`execve` of arm64 binary → host kernel rejects (agent01 wall 6); its own delegate/blocks/`[app run]` also rows 5/9/12 | **Pasteboard OK; dock helper fails** |
| 21 | `class_addMethod` adding a guest IMP to a **host** class (SDL delegate `applicationDockMenu:`) | `host_menu.mm:604-605` (free C function `DockMenuOfDelegate` `:630`) | Generic forward registers the arm64 IMP in the host method list; fires on Dock-icon right-click. Needs 08 §2.3 hooks (or a loud interim refusal) | **Latent fail/crash** |
| 22 | ARC + `@autoreleasepool` + `__weak` | `-fobjc-arc` (`native_app.py:259,289`); pools throughout `.mm` | `objc_retain/release/storeStrong/autoreleasePoolPush…` are GP host calls — correct for host objects; guest objects don't exist (row 4) | **OK host-only** |

Guest-class inventory (row 4/5/7 population), all in `tools/*.mm` unless noted:
`NEO98MenuTarget` (`host_menu.mm:109`), `NEO98LaunchDocuments` (`:328`),
`NEO98LaunchWatch` (`:362`), `NEO98GameMenuTarget` (`host_game_menu.mm:50`),
`NEO98GameService` (`:122`), `NEO98GuestWindow`/`NEO98GuestView` (`host_seamless.mm:137,175`),
`NEO98DropView`/`NEO98Assistant`/`NEO98Preferences` (`host_setup.mm:278,297,948`),
`NEO98StateCell`/`NEO98StateTable`/`NEO98StateGround`/`NEO98StateController`
(`host_state_window.mm:203,362,380,390`), `NEO98DockHelper` (`host_dock_helper.mm:64`),
`NEO98KodiCapture` (`host_media/capture_macos.mm:35`, optional build),
`AHLocationPermission`/`AHCameraReceiver` (`host_devices/macos.mm:22,28`),
`NEO98ProductKeyFormatter` (`host_product_key.h:7`).

## 6. What tl would need — in order

**Tier 0 — any Neo98 window at all (configured/dev path): fix SDL loading, prefer host substitution.**
Guest-`dlopen` interception (agent01 wall 1) is the general fix but leads straight into
SDL3's own guest ObjC classes (`SDLView`, window delegate, …) requiring rows 4/5 for SDL
itself. The cheap, sufficient alternative mirrors how tl already handles system
frameworks (`loader.c:451-453` `is_system_libname`, host `dlopen` in `resolve_symbol`):
treat `libSDL2-2.0.0.dylib`+`libSDL3.dylib` as **host-substituted** — dlopen the x86_64
sdl2-compat/SDL3 pair, resolve SDL symbols host-side *before* guest exports
(`hostcall.c:68-74` currently guest-first), and never guest-load them. Then SDL's internal
AppKit classes are host-native, `SDL_Init/CreateWindow/ShowWindow/UpdateTexture/
RenderPresent/PollEvent` are plain GP/pointer C calls the generic forward already handles,
Metal failure stays graceful, and the SDL window shows frames. Known residual fuses on
this tier, in firing order: scroll-monitor block (row 10) on first scrollwheel event;
`usingBlock:` observer (row 10) on fullscreen-menu end-tracking; `class_addMethod`
(row 21) on Dock-menu query; menu **actions** dead (row 6, cosmetic until Tier 1).

**Tier 1 — the assistant window (fresh-install first window): 08 core + 22 Phase 1.**
(a) 08's proxy-class registration + IMP stub/gate + nested-interpreter reentry
(08 §1-§6.5), with the `tl.c` refactors it depends on (TLS `Cpu*`, `tl_run_guest` status,
08 §5/§11.1 — same prerequisite as 22 §4.3). Scope for "window shows and Quit works":
`NEO98Assistant` as `NSApp`/`NSWindow` delegate, `NEO98DropView` as content view
(`draggingEntered:`/`performDragOperation:`), button target/action (`install:`, `cancel:`,
`chooseIso:`…), `NSTextFieldDelegate`/`NSFormatter` on key-edit, plus host-runtime
`respondsToSelector:` queries against the proxy. (b) 22 Phase 1 (22 §15):
`_NSConcrete*` data binding (§4.1), `_Block_copy/release/object_assign` emulation (§5),
and the libdispatch catalog **preferring `_f` twins** (§9.2) — `dispatch_async` at
`host_setup.mm:917` is on the first-window path and needs no fake host block via
`dispatch_async_f`. Interim safety (also Tier 1): loud-fail on uncatalogued block-taking
imports (22 §9.3 safety net) instead of blind-forwarding arm64 blocks into libdispatch,
and refuse/loud-fail `class_addMethod` with a guest IMP (08 §2.3) until hooks land.
(c) Struct-marshal fix on the guest→host path (row 8): per-eightbyte FP packing and
NSRect sret (host buffer ↔ guest regs/`x8`), i.e. apply 08 §6.2–6.4 classifiers inside
`try_msgsend`. Without it the assistant window sizes wrong (`setContentSize:`) and every
NSRect-returning getter is a corruption risk.

**Tier 2 — functional Neo98:** full 22 §9.4 block catalog for AppKit/Metal block APIs
(monitor handler, observer blocks, `NSTimer` blocks, `NSTask` handlers, completion
handlers, enumeration, `addCompletedHandler:`); 08 §2.3 dynamic-registration hooks
(row 21); seamless mode (row 18 — same trampoline machinery, larger signature surface,
incl. `NSEvent` responder methods); dock-helper subprocess model (row 20: tl re-exec of
arm64 helpers or a host-native helper binary); exception conversion (08 §9 follow-up).

## 7. Bottom line

Neo98's GUI is unusually tl-friendly in shape — the screen is SDL C calls, the menu bar
and modal panels are host-class messages, and Metal degrades gracefully — but its
*first* windows are guarded by exactly the two unimplemented mechanisms: SDL arrives via
a runtime `dlopen` tl doesn't intercept (Tier 0, host-SDL substitution suffices), and the
fresh-install assistant is three guest-defined classes deep with a main-queue block
before `[NSApp run]` even starts (Tier 1 = 08 trampolines + 22 Phase-1 blocks). Nothing
in the GUI layer needs new loader work; the loader already binds every host classref.
