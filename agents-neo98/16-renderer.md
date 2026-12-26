# 16 — Neo98 macOS presentation path, audited for tl (Intel x86_64 host)

Scratch: `/tmp/neo98-a16` (unused further). Sources: Neo98 at `/tmp/neo98`
(read-only), tl at `TranslationLayer/src/hostcall.c` (line numbers current
at writing). Host is Intel x86_64 macOS: `/System/Library/Frameworks/*`,
`/usr/lib/libobjc.A.dylib`, deprecated OpenGL and Metal (where the GPU
supports it) all exist as x86_64 slices, and tl forwards them
(`src/loader.c:451-453` `is_system_libname` — system/framework deps are
never loaded as guest images; their symbols resolve to host via
`resolve_symbol`, `src/hostcall.c:75-100`).

## TL;DR

- **Window presentation is SDL_Renderer, not OpenGL, not direct Metal.**
  The Win98 framebuffer is a CPU pixel array (`User::Pixels()`) blitted
  each frame through one streaming `SDL_Texture`:
  `SDL_UpdateTexture` + `SDL_RenderCopy` + `SDL_RenderPresent`
  (`tools/neo98_host.cpp:6629-6631, 6690, 6800`). No
  `SDL_GL_CreateContext`, `NSOpenGLContext`, `CGLContext`, `SDL_WINDOW_OPENGL`
  or `SDL_WINDOW_METAL` anywhere in `src/` or macOS `tools/` (grep: only
  Linux EGL/Vulkan code matches).
- With `SDL_RENDERER_ACCELERATED` on macOS, SDL's renderer driver is
  **Metal into a `CAMetalLayer`** — Neo98's own comment at
  `tools/host_seamless.mm:268-270`: *"The renderer of SDL draws into a
  CAMetalLayer of a view below the content view"*. So the accelerated path
  is: guest SDL (Cocoa video + Metal renderer) → host AppKit/Metal.
- **Neo98's own Metal backend is a separate, off-screen rasterizer** for
  guest Direct3D/OpenGL/Glide 3D (`tools/host_metal.mm`, behind
  `src/gpu_backend.h`). It never presents to a drawable; results are
  read back to CPU pixels (`Sync`, `src/gpu_backend.h:17-22, 345-348`)
  and then go out through the SDL texture above. Guest "OpenGL" is a
  software GL 1.1 state machine (`src/opengl_context.cpp`) whose Flush
  calls `Gpu::Backend::Begin/Draw/End` (`src/opengl_context.cpp:690-741`);
  there is no host GL context at any point.
- **Under tl, use the dummy video driver.** `SDL_VIDEODRIVER=dummy` +
  `NEO98_GPU=none` reduces presentation to pure C function-call
  marshaling in guest SDL (software renderer over an in-memory surface).
  The Cocoa/Metal path is object-model-heavy in both directions and hits
  tl's two known walls: messages to guest-defined classes return nil,
  and host→guest IMP calls have no trampoline (README:78 explicitly
  lists "Metal/custom-drawn views" as not yet).

## 1. What draws the frame, per mode

| Mode | Presenter | Evidence |
|---|---|---|
| Normal window (default, `seamless=false` `neo98_host.cpp:1854`) | SDL_Renderer: one `SDL_TEXTUREACCESS_STREAMING` ARGB8888 texture, `SDL_UpdateTexture` → `SDL_RenderClear` → `SDL_RenderCopy` → `SDL_RenderPresent` | create `neo98_host.cpp:2257-2267, 2299`; per-frame `6629-6800` (overlay/Glide texture `6646-6661` is the same pattern) |
| Accelerated renderer (macOS default) | SDL2/sdl2-compat **Metal renderer** into `CAMetalLayer` of SDL's Cocoa view | `SDL_CreateRenderer(..., SDL_RENDERER_ACCELERATED\|PRESENTVSYNC)` `2262-2263`; CAMetalLayer comment `host_seamless.mm:268-270` |
| No display (tests) | `SDL_CreateRenderer(..., SDL_RENDERER_SOFTWARE)` fallback; dummy video driver has no window at all | `2264-2266` comment + code |
| Seamless (opt-in `--seamless`, `2021`) | Per-guest-window `NSWindow`+`NSView` (Neo98-defined classes `NEO98GuestWindow`/`NEO98GuestView`, `host_seamless.mm:137-254`), picture set as `layer.contents` from `CGImageCreate` | `HostSeamless::Present` called `neo98_host.cpp:6496`; impl `host_seamless.mm:401-508`, image at `501-504` |
| Guest 3D (D3D 5-9 / GL 1.1 ICD / Glide) | Neo98 guest-side drivers → `Gpu::Backend` → **Metal offscreen** (`MTLTexture` render targets, command buffers) → CPU readback into the same framebuffer | backend contract `src/gpu_backend.h:1-14, 297-378`; Metal `tools/host_metal.h:1-5`, `host_metal.mm:1043+` |

`frame_pixels()` (`neo98_host.cpp:130-140`) is the source: `User::Pixels()`
(or console pixels) — already-composited ARGB CPU bytes. Presentation is
therefore a 2D blit by construction; all GPU work is upstream of it.

## 2. Startup: everything rendered/created BEFORE any Win98 program runs

Call chain in `tools/neo98_host.cpp` `main` (starts `:1684`):

```
main (:1684)
├─ settings/game-machine parse, OpenWithoutMachine (:1694-1754)
│    └─ only for launchd/Finder launches (ppid==1, bundle): StartVideo early
│       (:1049-1063, :1117) + HostMenu::LaunchWatch — not the tl terminal case
├─ drives/registry/WININIT (no rendering) (:1893-1988)
├─ exe+font load (:2062, :2134-2157)
├─ SDL_VIDEODRIVER=dummy ⇒ SDL_AUDIODRIVER=dummy (:2160-2161)
├─ StartVideo() (:2162 → def :943-973)
│    SDL_SetHint ×5 (:951-970: warp-relative, touch-mouse, ALLOW_TOPMOST,
│    MAC_FULLSCREEN_SPACES=0, MAC_SCROLL_MOMENTUM) → SDL_Init(SDL_INIT_VIDEO) (:971)
├─ hardware.Install() (:2163), audio/net/COM installs (no GPU)
├─ ★ HostGpu::Install() (:2208-2209) → tools/host_gpu.h:12-17
│    └─ NEO98_GPU=none? ⇒ nullptr, stop.
│       else HostMetal::Install() → tools/host_metal.mm:2766-2781
│         ├─ NEO98_NO_DIRECT3D set? ⇒ nullptr (:2772)
│         └─ MetalBackend::Open() (:1046-1078):
│             MTLCreateSystemDefaultDevice() (:1048)
│             [device newCommandQueue] (:1050)
│             [MTLCompileOptions new] + [device newLibraryWithSource:…] (:1052-1053)
│               — compiles the whole D3D shader source up front
│             [library newFunctionWithName:] ×11 (:1059-1070)
│             device.name (:1071), device.supportsBCTextureCompression (:1073)
├─ ★ SDL_CreateWindow(800·scale×600·scale, SDL_WINDOW_HIDDEN[|FULLSCREEN_DESKTOP]) (:2257-2259)
│    (no OPENGL/METAL/VULKAN window flag)
├─ ★ SDL_CreateRenderer(window,-1, ACCELERATED | (NEO98_UNCAPPED?0:PRESENTVSYNC)) (:2262-2263)
│    └─ on failure: SDL_CreateRenderer(..., SDL_RENDERER_SOFTWARE) (:2266)
└─ ★ SDL_CreateTexture(renderer, ARGB8888, STREAMING, 800×600) (:2267)
   SDL_SetTextureBlendMode(NONE) (:2299)
   HostMenu::Install() (:2336) → tools/host_menu.mm:470-604
     (creates NSApplication if absent :476-484; builds NSMenu tree :487-602;
      NSNotificationCenter observer with a block :599-602)
   …
   new X86::Application (:2412) → a->Start(exe,font,…) (:2507)  ← first Win98 code
```

Key points:

- **Three independent GPU/AppKit touches happen before guest boot**, and
  they are separately switchable: (a) `SDL_Init(VIDEO)` (Cocoa: builds
  `NSApplication` + SDL's delegate), (b) Neo98's Metal backend
  device+queue+shader-library compile, (c) SDL renderer creation (Metal
  renderer: its own device/queue/pipeline + `CAMetalLayer` attach).
  `NEO98_GPU=none` disables only (b). Only the dummy video driver
  disables (a)-Cocoa and (c)-Metal.
- Metal backend creation is **not** tied to any 3D program existing —
  `Install()` runs unconditionally in `main`. On an Intel Mac whose GPU
  has no Metal device, `Open()` returns false → backend nullptr →
  display driver offers no HAL/GL (software paths,
  `src/gpu_backend.h:11-13`), no crash.
- Later, per-guest-program: guest OPENGL32 `wglCreateContext` →
  Neo98 ICD `DrvCreateContext` (`src/x86_opengl.cpp:52-68` entries,
  `:107` availability) → `OpenGL::Context` software state machine.
  Likewise D3D HAL device creation and Glide are gated on
  `gpu_backend != nullptr` (`src/x86_opengl.cpp:107`,
  `src/x86_glide.cpp:87`). No host GL/Metal context creation is
  involved in those either — the backend draws to offscreen textures
  created lazily per surface (`host_metal.mm:1122-1126`).

## 3. Environment variables / flags that shrink it to a 2D blit

All `NEO98_*` found in the render path (`src/`, `tools/host_metal.mm`,
`tools/host_gpu.h`, `tools/neo98_host.cpp`):

| Var | Effect | Anchor |
|---|---|---|
| `SDL_VIDEODRIVER=dummy` (+`SDL_AUDIODRIVER=dummy`) | **The headless switch.** No Cocoa window/AppKit delegate in SDL; accelerated renderer request fails → software renderer (`neo98_host.cpp:2264-2266`). Used by ~every `tools/test_*_host.py`. `StartVideo` auto-sets audio dummy (`:2160-2161`) | `neo98_host.cpp:1039-1040, 2160-2161, 2266` |
| `NEO98_GPU=none` | Skip `HostMetal::Install()` entirely → no `MTLCreateSystemDefaultDevice`, no shader compile. D3D HAL/GL/Glide then unavailable (software/emulation paths) | `tools/host_gpu.h:14-15`; build-time twin `--gpu none` (`tools/host_build_options.py:15-16, 39-49`) |
| `NEO98_NO_DIRECT3D=1` | Same, checked inside `HostMetal::Install` (belt-and-braces if some other caller installs) | `tools/host_metal.mm:2772` |
| `NEO98_NO_OPENGL=1` | Guest stays on OPENGL32's own software implementation; ICD not offered | `src/x86_opengl.cpp:25-26, 107` |
| `NEO98_NO_GLIDE=1` | `GLIDE2X.DLL` not offered; Metal `Glide()` false | `src/x86_glide.cpp:15, 87`; `tools/host_metal.mm:1885` |
| `NEO98_UNCAPPED=1` | Drops `SDL_RENDERER_PRESENTVSYNC` (no CVDisplayLink in SDL present path) and DDRAW pacing waits | `neo98_host.cpp:2260-2263`; `src/x86_ddraw_driver.cpp:173` |
| `NEO98_HOST_SCREEN=WxH` | Fakes display bounds for the dummy driver (its usable area is 1024×768) | `neo98_host.cpp:387-390, 414-415` |
| `NEO98_D3D_NO_TNL / _DX7_DRIVER / _DX8_DRIVER / _NO_PIXEL_SHADERS / _NO_VERTEX_SHADERS` | Capability downgrades **after** device creation — do not save startup cost | `tools/host_metal.mm:1084-1088` |
| `NEO98_METAL_STATS=1`, `NEO98_RENDER_PROFILE=1`, `NEO98_TRACE_OPENGL/D3D/GLIDE` | Diagnostics only | `host_metal.mm:1036`; `src/render_profile.h:16`; `src/x86_opengl.cpp:328` |
| `NEO98_OPENGL_BATCH=0` | Disables GL batch queue (perf feature, not correctness) | `src/x86_opengl.cpp:216-218` |

Flags: **default is already minimal presentation** — seamless off
(`seamless=false`, `:1854`; `--seamless` `:2021` opts in), one window,
one texture. `--desktop WxH` (`:2009-2018`) / `--scale N` only size it.
There is **no flag to skip `HostMenu::Install()`** (`:2336` unconditional)
and none to force SDL's software renderer short of the dummy driver
(SDL also honours its own `SDL_RENDER_DRIVER=software` env/hint, but
Neo98 never sets it, and on Cocoa that still leaves SDL's guest-defined
view/delegate classes in play — see §4).

Build-time note: `--gpu none` does not unlink Metal —
`tools/native_app.py:767` always compiles/links `host_metal.mm`
macOS-side; it only makes `Install()` return null at runtime. Under tl
the framework load itself is cheap (host class registration), the
expensive part is device/library creation, which the env avoids.

### Minimal/headless config (recommended under tl)

```sh
SDL_VIDEODRIVER=dummy SDL_AUDIODRIVER=dummy \
NEO98_GPU=none NEO98_NO_OPENGL=1 NEO98_NO_GLIDE=1 NEO98_NO_DIRECT3D=1 \
NEO98_UNCAPPED=1 NEO98_HOST_SCREEN=1024x768 \
./tl-run neo98-host EXE FONT          # no --seamless, no --fullscreen
```

Caveats: `HostMenu::Install()` still runs even under dummy — with no
`NSApp` it creates one itself (`host_menu.mm:476-484`,
"another SDL video driver than Cocoa" branch) and installs a menu
whose target class is Neo98-defined (see §4.3). It does not create
windows or touch the GPU, and SDL dummy tests pass through it today.
An even more minimal runner exists for pixel-only work: the probe/test
runners (`tools/probe_dos_vm.cpp:1096` installs the GPU backend only
under `NEO98_PROBE_GPU`; plain test mains construct
`X86::Application` directly with no SDL window, menu, or Metal at all).

## 4. Assessment under tl (guest = arm64 Neo98+SDL, interpreted)

tl loads guest SDL as an arm64 image; its system deps (AppKit, Metal,
QuartzCore, IOKit, CoreGraphics, libobjc, libSystem) stay host
(`loader.c:451-453, 509`). Guest→host calls go through
`host_call_dispatch` (`hostcall.c:459+`): signature-specialised cases,
then the generic SysV gate (`tl_host_call`/`tl_host_call_fp`,
`src/host_call.s:1-106` — 6 GP regs + up to 8 stack slots, xmm0-7).

### 4.0 The ObjC gate: `try_msgsend` (`hostcall.c:266-373`, entered `:620-622`)

Current behaviour, precisely:

- Only `objc_msgSend`, `objc_msgSend_stret`, `objc_msgSendSuper`,
  `objc_msgSendSuper_stret` are intercepted (`:620`). Everything else
  named in the runtime (`objc_msgSendSuper2`, `objc_getClass`,
  `sel_registerName`, `class_*`, `objc_allocateClassPair`, …) takes the
  **generic tail** — a raw host call with guest registers. For pure
  C-shaped runtime functions returning host pointers/scalars that is
  exactly right (host SEL/Class/id pointers are valid VAs in the shared
  process; guest memory is host-mapped).
- Selector canonicalisation assumes `x1` points at a NUL-terminated
  name string: it byte-copies up to 500 B from the guest SEL pointer
  (`:271-274`) and re-registers with the host runtime
  (`sel_registerName`, `:275`). That matches compiler-emitted messages:
  guest SELs in the file are `char*` into `__objc_methname` via selrefs
  (`agents-next/35-guest-objc-runtime.md:142-146`). It does **not**
  match a host-canonical SEL obtained from a forwarded
  `sel_getUid`/`sel_registerName` call (opaque struct pointer — first
  bytes are a pointer, not the name). SDL/Metal wrapper code that
  round-trips runtime-minted SELs into `objc_msgSend` would be
  mis-canonicalised → garbage selector → host `doesNotRecognizeSelector:`.
- **Host receiver** (isa ∉ guest regions, `:278`): looks the method up
  host-side (`object_getClass` → `class_getInstanceMethod`/
  `class_getClassMethod`, `:290-292`; super form `:284-288`), reads the
  host type encoding (`:299`), and marshals args by encoding — GP,
  scalar FP, FP-HFA structs ≤16 B, GP structs ≤16 B, larger structs via
  stack bytes (`:314-351`), variadic tails partially (`:352-359`) —
  then calls host `objc_msgSend` via `tl_host_call_fp` (`:362`),
  returning GP in x0 and FP/HFA≤16 B in v0 (`:364-370`). If no method
  is found it falls back to a blind forward with raw `x2..x5`+stack
  (`:295-297`) — correct only for GP-only signatures.
- **Guest receiver** (isa ∈ guest regions): returns nil, always
  (`:278-282`). **Nil receiver**: returns 0 (`:277`).
- Return-struct holes: GP-struct returns (e.g. `NSRange`) are not
  reconstructed (only FP scalar and FP-HFA ≤16 B handled at
  `:367-369`); FP-HFA returns >16 B (the common `CGRect`/`CGSize`
  32 B case from `frame`/`bounds`) fall through with just rax in x0 —
  guest reading v0–v3 gets garbage/zero. `_stret` handling is the
  legacy guess (`gp0 = x8` at `:310`; arm64 clang doesn't emit it,
  `agents-app/10-msgsend-bridge.md:95`).
- Exceptions: a host `NSException` raised inside `tl_host_call_fp`
  unwinds through the hand-written gate in `host_call.s` (no CFI
  personality) — unhandled today (`agents-next/39-objc-exceptions-crossing.md`).

**Verdict on the prompt's question:** host objects returned as opaque
pointers and messaged back by guest code *do* forward correctly for the
common shapes — id/BOOL/enum returns, pointer/scalar/FP args ≤6 regs,
small structs — which is how the verified MiniApp path works
(`README.md:75`). It breaks on: runtime-minted (host) SELs, >16 B
FP-HFA returns, GP-struct returns, `objc_msgSendSuper2`, FP args in
the blind-fallback path, and any thrown exception.

### 4.1 Pure C marshaling — likely OK under tl

| Piece | Why |
|---|---|
| SDL dummy/offscreen video + **software renderer**: all state in guest C structs; texture upload is `memcpy` | No ObjC at all in the driver; generic gate handles scalar/pointer calls; >6-arg calls use the stack path (`hostcall.c:724-728`) |
| `MTLCreateSystemDefaultDevice()` (C function → `id`) | Single pointer return via generic gate |
| `dlsym("MTLCreateSystemDefaultDevice")` etc. | Explicitly special-cased: guest `dlsym` → `resolve_symbol` host lookup (`hostcall.c:696-701`) |
| CoreGraphics C API used by seamless image path: `CGImageCreate` (11 args), `CGDataProviderCreateWithCFData`, `CGColorSpaceCreateDeviceRGB`, `CFRelease` | Pointer-in/pointer-out C calls; 11 args exceed 6 regs → rely on stack-args path — plausible but unproven; float args to CG functions would need the FP path (generic C FP args are a known gap, `README.md:78`) |
| IOKit HID/gamepad: `IOServiceMatching`, `IOServiceGetMatchingService`, `IOIteratorNext`, `IOObjectRelease` | `CFDictionaryRef` in, `io_service_t` (int) out; host CF objects passed back opaquely, never dereferenced by guest — the ideal forwarding shape |
| `objc_getClass("NSWindow")`, `sel_getUid`, `objc_allocateClassPair` as bare calls | Generic gate returns host Class/SEL pointers correctly (the danger is their *use*, §4.2) |

### 4.2 Object-model-heavy — breaks or fragile under tl

| Piece | Failure mode |
|---|---|
| **SDL Cocoa driver itself** (accelerated *and* software renderer on Cocoa): defines guest ObjC classes (`SDLView`, window delegate, app delegate…) and messages its own instances | Guest→guest messages hit `:279-282` → **nil**. `[self.window …]`, delegate getters, etc. silently return nil/false → SDL logic derails. Worse, `objc_allocateClassPair` is host-forwarded, so a *host* class gets registered with **arm64 guest IMPs**; when AppKit later dispatches events (`drawRect:`, `mouseMoved:`, …) it calls those IMPs natively → executes arm64 bytes as x86_64. No trampoline exists (`README.md:78`). Fatal. |
| **`objc_msgSendSuper2`** (what modern clang emits for `[super …]`) | Not in the intercept list (`:620`) → generic tail forwards guest `x1`=superclass/`x2`=guest-name-char* verbatim to host `objc_msgSendSuper2` → misdispatch/crash. Hits SDL view subclasses and any guest `[super]` call. |
| **Metal renderer internals** (SDL side): `CAMetalLayer` attach, `[view layer]`, layer property sets, `nextDrawable`, pipeline/descriptor chains (`pass.colorAttachments[0].texture =`, subscripting) | Guest→host direction mostly forwards (host receivers, GP/id args) via §4.0 typed path. Fragile spots: `frame`/`bounds` 32 B FP-HFA **returns** dropped (`:369` caps at 16 B); runtime-minted SELs mis-canonicalised; methods found only via protocol (`MTLDevice` etc. are protocols — concrete class lookup usually still finds the IMP, else blind fallback loses FP/struct args); `NSError**` out-params work only because guest/host share one VA space. And the draw itself is driven by host→guest `drawRect:` on SDL's guest view class → §4.2 row 1. |
| **Neo98 Metal backend** (`host_metal.mm` as guest code): `[device newLibraryWithSource:options:error:]`, `[MTLTextureDescriptor …]`, property setters, `supportsBCTextureCompression`, shader compile of the full D3D source at startup | Same host-receiver forwarding as above (the `Open()` sequence §2 is ~15 messages: `newCommandQueue`, `newFunctionWithName:` ×11, one `NSError**` out-param). Plausible to *mostly* work; startup cost is a full shader compile interpreted message-by-message. Any validation `NSException` kills the process (§4.0). Avoidable entirely with `NEO98_GPU=none`. |
| **Seamless mode**: `NEO98GuestWindow`/`NEO98GuestView` (guest classes, `host_seamless.mm:137-254`), per-window `CGImageCreate`→`layer.contents` | Alloc/init messages go to guest-defined classes → nil receivers (`:279`); host AppKit event dispatch to guest IMPs → crash. Do not enable under tl. |
| **Neo98 menu** (`NEO98MenuTarget`, `host_menu.mm:109+`): `[[NEO98MenuTarget new] …]` from guest code | Guest→guest message → nil target (`:279`). Menu bar objects (host classes) build fine; item actions never reach guest code (and a clicked item would dispatch host→guest into arm64 IMPs). Cosmetic under dummy; fatal only if a menu action is ever delivered. |
| **Blocks / GCD** (`host_menu.mm:599-602` observer block; SDL internals) | tl: "GCD/libdispatch blocks" not yet (`README.md:78`). Block literals are guest code pointers passed to host — host invoking them = same host→guest wall. |
| **Exceptions as control flow** (AppKit `doesNotRecognizeSelector:`, Metal validation) | Unhandled through the SysV gate (§4.0). First unexpected selector can abort the run instead of degrading. |

### 4.3 Net assessment

- **Dummy video + software renderer + `NEO98_GPU=none`**: presentation
  is a memcpy into a guest-side surface. Every remaining host touch is
  a pure C call or a host-class message with simple signatures. This is
  the only config that avoids guest-defined ObjC classes, `CAMetalLayer`,
  and host→guest IMP dispatch entirely. Recommend as the tl baseline.
- **Cocoa window (even with software renderer)**: fails at SDL's own
  guest classes before presenting a frame (nil returns + host→guest
  IMP dispatch). Not a renderer-choice problem — `SDL_RENDER_DRIVER`
  cannot fix it.
- **Metal renderer / Neo98 Metal backend**: guest→host forwarding is
  *mostly* capable (typed path + blind fallback, MiniApp-proven for
  simple shapes), but is defeated by Super2, >16 B struct returns,
  host-minted SELs, exceptions, and — decisively — the host→guest
  callback direction (`drawRect:`). Treat as blocked until trampolines
  land; also `README.md:78` already lists Metal/custom-drawn views as
  not yet.
- With those off, tl still exercises: `SDL_Init` dummy path, software
  texture blit, `HostMenu::Install` AppKit creation (host receivers,
  nil menu target — benign), and all of Neo98's Win98 emulation
  (which needs no host GPU: D3D/GL/Glide fall back to software paths,
  `src/gpu_backend.h:11-13`).
