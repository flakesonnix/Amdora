# 28 — CALayer, Layer-Hosting, and Metal Views: Deferred in v1

**Verdict up front:**

- **v1 minimal app = one window, one non-layer-backed `NSView`, classic
  AppKit drawing only (`drawRect:`). `wantsLayer` stays `NO` by default
  and is never turned on by the template.**
- **No `CALayer`/`CAMetalLayer` custom views, no `MTKView`, no direct
  `IOSurface`/`CVPixelBuffer` backing in v1** — not stubbed, not silently
  downgraded. A guest that requests layers or Metal fails loudly with a
  named diagnostic, consistent with `agents/17-frameworks-gui.md` §1.2.
- The window backing store itself (an `IOSurface` owned by
  WindowServer/AppKit) is fine and unavoidable — it is *not* a layer.
  What v1 avoids is the guest owning, committing, or presenting surfaces
  through Core Animation or Metal. Re-entry is gated on the v2/v3 proxy
  and broker work in `17` §6, not on a single missing class.

---

## 1. Decision summary

| Mechanism | v1 minimal app | Guest binary that uses it |
|---|---|---|
| `NSWindow` with buffered backing, non-layer-backed content view | ✅ the only supported path | ✅ |
| `drawRect:` / `lockFocus` AppKit + CG primitives | ✅ | ✅ |
| `view.wantsLayer = YES`, `+layerClass` override, `drawLayer:inContext:`, `updateLayer` | ❌ never requested | Loud reject (§5) |
| Guest `CALayer` tree (`CAShapeLayer`, `CATextLayer`, animations…) | ❌ | Loud reject |
| Layer-hosting a remote/out-of-process layer tree | ❌ | Loud reject |
| `MTKView` / `CAMetalLayer`, `MTLDevice`, `*.metallib` | ❌ | Loud reject |
| Direct `IOSurfaceCreate`, `CVPixelBuffer` IOSurface backing, scanout | ❌ (host AppKit owns surfaces) | Loud reject |
| SwiftUI `NSHostingView` | ❌ in v1 (Swift-runtime wall, `17` §3.3 — see §2.3 note) | Loud reject |

---

## 2. How pixels normally reach the screen

Three different owners can hold the surface that ends up on the display.
Conflating them is the usual source of "just set `wantsLayer = YES`" scope
creep, so keep them separate:

```
Non-layer-backed (v1)        Layer-backed (deferred)        Metal (deferred)
-----------------------      -------------------------      -----------------
guest drawRect:              guest CALayer tree             MTKView (CAMetalLayer)
  -> AppKit/CG drawing         -> CATransaction commit        -> MTLCommandBuffer
  -> window backing store      -> CARenderServer/            -> drawable IOSurface
     (IOSurface owned by         WindowServer renders           texture
      WindowServer)              layer textures (GPU)        -> presentDrawable()
  -> WindowServer composite  -> WindowServer composite       -> WindowServer composite
```

### 2.1 Window backing store (`IOSurface`, host-owned)

- Every on-screen `NSWindow` has a backing store managed by AppKit/
  SkyLight on behalf of WindowServer. On modern macOS that store is an
  `IOSurface`: CPU-mappable, GPU-readable shared memory identified by an
  `IOSurfaceID`, with Mach-port send rights passed cross-process.
- AppKit/CG draw into it (through a bitmap `CGContext` over the surface);
  a display/flush cycle sends the damage region to WindowServer, which
  composites all window surfaces in z-order at the display refresh rate.
- Size is in *backing pixels* (`points × backingScaleFactor`, so 2× on
  Retina), row bytes are padded/aligned, and a resize allocates a new
  surface and retires the old one after in-flight frames drain.
- **Guest implication:** the guest never allocates this surface and never
  sees the `IOSurfaceRef` — and in v1 it must not try (§4). An
  interpreter-side guest holding a raw surface pointer/port would need a
  per-surface proxy (id, mapping, lifetime, resize retirement) for what
  AppKit already does for free. The minimal app simply draws and lets the
  host own the surface.

### 2.2 Local layer tree (`CALayer`, guest-committed)

- With `wantsLayer = YES`, an `NSView` gets a `CALayer` (or the subclass
  returned by `+layerClass`), and AppKit mirrors frame, opacity, clipping
  and mask state onto it. `drawRect:` output is redirected to the layer's
  own backing store instead of the window's.
- The guest then builds a tree of host `CALayer` objects and commits it
  with `CATransaction`. CARenderServer/WindowServer renders that tree on
  the GPU, and **animations run server-side** — guest code is not invoked
  per frame, and invalidation (`setNeedsDisplay`) means "re-render this
  layer's contents", not "redraw into the window".
- Proxy cost in the translator: every `CALayer` is a host object with a
  large, mutable property surface (`contents` as `CGImage`/`IOSurface`,
  `contentsScale`, filters, masks, sublayers, animations), plus commit-
  timing semantics. Mirroring that object graph faithfully from guest
  memory is a project on its own (`17` §3.2/§3.4), and it buys the
  minimal app nothing — its UI is static.

### 2.3 Layer-hosting (remote layer tree, doubly out)

- *Layer-hosting* properly means the layer tree lives in **another
  process** and the app hosts it by reference (a remote layer server
  name/ID handed to a host layer, e.g. the AppKit layer-hosting view
  factory and the CA remote-layer machinery behind out-of-process
  rendering such as WebKit's GPU process). It needs a CA-server bootstrap
  handshake and rights transfer keyed to process identity
  (`17` §5) — strictly harder than §2.2.
- Terminology trap: SwiftUI's `NSHostingView` is **not** CA layer-hosting;
  it hosts a SwiftUI hierarchy inside AppKit. It is still out in v1, but
  because of the Swift-runtime/ObjC wall (`17` §3.3), not because of
  layers. Don't let either reading sneak a v1 exception in through the
  name.

### 2.4 Metal views (`MTKView` / `CAMetalLayer`, guest-presented)

- `MTKView` is an `NSView` whose `+layerClass` is `CAMetalLayer`. Each
  frame the guest takes `nextDrawable` — a texture backed by an
  `IOSurface` — encodes a `MTLCommandBuffer` against a guest
  `MTLDevice`/`MTLRenderPipelineState`, and calls `presentDrawable:`,
  which commits the surface into the layer transaction for WindowServer.
- Everything §2.2 costs, plus: a proxied GPU device and command queues,
  shader compilation/loading (guest `.metallib` is AIR bytecode for a
  target the host pipeline may not accept, `17` §3.4), drawable-pool
  backpressure, and GPU watchdog kills owned by another process.
- A Metal triangle is therefore *most* of the layer+Metal budget with
  none of the compatibility, exactly the trap `17` §6.1 warns against.

---

## 3. Why each is out in v1 (one line each)

| Path | Blocking cost |
|---|---|
| Window `IOSurface` (direct guest access) | Cross-process kernel object behind a CF/Mach-port handle; per-surface proxy + lifetime tracking for zero minimal-app benefit |
| `CALayer` tree | Host object graph + server-side animation/commit semantics; ObjC split-brain (`17` §3.2) |
| Remote layer-hosting | Second process's layer server + identity/rights handshake (`17` §5) |
| `MTKView`/`CAMetalLayer` | Layer tree **plus** proxied GPU device, shader ingestion, present/backpressure protocol (`17` §3.4) |

None of these is "one more stub class". Each is an object-model and
session-membership problem, and a hollow stub (a `CALayer` that silently
does nothing, a `CAMetalLayer` whose `nextDrawable` returns nil) produces
the worst failure mode: a linked, launched, permanently black window.

---

## 4. What to avoid in v1 (concrete list)

The minimal-app template — and any guest it claims to support — must not,
in code, link dependencies, or delegate implementations:

- **Layer-backed views:** `wantsLayer = YES` (or `setWantsLayer:YES`),
  overriding `+layerClass`, `drawLayer:inContext:`,
  `updateLayer`/`wantsUpdateLayer`.
- **Direct layer trees:** `CALayer`/`CAShapeLayer`/`CATextLayer`/
  `CAGradientLayer` allocation, `addSublayer:`, `layer.contents`,
  `CATransaction`, `CAAnimation`/`CABasicAnimation`, layer filters/masks.
- **Layer-hosting:** layer-hosting view factories, remote/host layer
  objects, embedding a layer tree owned elsewhere.
- **Metal:** `MTKView`, `CAMetalLayer`, `MTLCreateSystemDefaultDevice`,
  command queues/buffers, `newLibraryWithFile:` / `.metallib` loading,
  `nextDrawable`/`presentDrawable:`.
- **Direct surfaces:** `IOSurfaceCreate`/`IOSurfaceLookup`,
  `CVPixelBufferCreate` with IOSurface properties (or
  `CVMetalTextureCache` bridging to Metal) for guest-owned drawing.
  (Reading a screenshot back host-side for tests is fine — §6.)
- **Same-class neighbours:** `NSOpenGLView`/CGL drawing views — owned
  GPU drawable, same proxy problem, out for the same reason.

CI/source gate for the template: reject `wantsLayer = YES`,
`layerClass`, `CALayer`, `CAMetalLayer`, `MTKView`, `IOSurfaceCreate` in
minimal-app sources. If a future AppKit default ever flipped layer-backed
on, the gate — not a hope — is what catches it.

---

## 5. Minimal-app contract: layer-backed off by default

```objc
// Root content view of the minimal app. This is the whole contract:
PlainView *view = [[PlainView alloc] initWithFrame:contentRect];
view.wantsLayer = NO;            // explicit defensive OFF; never YES in v1
window.contentView = view;       // NSWindow backing stays host/AppKit-owned

// PlainView: no +layerClass, no drawLayer:, no updateLayer.
// Drawing happens only here, into the window backing store (§2.1):
- (void)drawRect:(NSRect)dirtyRect {
    [[NSColor windowBackgroundColor] setFill];
    NSRectFill(dirtyRect);
    // AppKit/CG primitives (NSBezierPath, NSString drawing, …) only.
}
```

Rules that follow from it:

1. **Off means off everywhere the guest controls it** — root view,
   subviews, and any view factory in the template. Assert
   `wantsLayer == NO` after setup in debug builds.
2. **Resize/Retina without layers:** AppKit reallocates the window
   backing store and replays `drawRect:` with the new
   `backingScaleFactor`; use `convertRectToBacking:` where pixel-exact
   output matters. No `contentsScale`, no layer resize transactions.
3. **Accepted v1 costs:** full-ish redraws on damage, no server-side
   animation, no layer-cached image compositing, possible flicker on
   live resize. All acceptable for a static minimal UI; all are the
   *point* — they are what layer-backed rendering would have bought.
4. **Guest (non-template) binaries that turn layers/Metal on** get the
   `17` §1.2 treatment — reject at the call, naming class and selector,
   exit nonzero (126, matching the translator's unsupported convention):

   ```
   [tl] unsupported in v1: layer-backed/Metal view
     class=MTKView selector=layerClass (CAMetalLayer)
     minimal app must use non-layer-backed drawRect: views (agents-app/28)
   ```

   Never silently flip a guest's `wantsLayer = YES` to `NO`: the guest
   may dereference `view.layer`, set `layer.contents`, or wait on
   animation callbacks, and a quiet `nil` layer turns a scope decision
   into a debugging tarpit.
5. **Caveat — host-internal layers:** host AppKit may use layers
   internally for some of its own controls/materials inside the host
   process. That is the host's business and does not create a guest
   `CALayer` obligation. The v1 rule governs *guest-visible* layer
   requests; audit the stubbed control subset for any that leak a
   guest-visible `layer` before admitting them.

---

## 6. Acceptance fixtures

- **Positive:** minimal app draws text/filled rects via `drawRect:`,
  survives resize and 1×↔2× backing-scale change, closes cleanly.
  Pixel verification is host-side (capture the host window's bitmap in
  the native helper/test harness) — never by guest `IOSurface` access.
- **Negative (each must fail fast with the §5 diagnostic, no window):**
  a build that sets `wantsLayer = YES`; a view overriding `+layerClass`
  to a `CALayer` subclass; an `MTKView`/`CAMetalLayer` triangle; a guest
  linking QuartzCore/Metal only for layers.
- **Gate fixture:** template sources pass the §4 grep gate in CI.

---

## 7. Risks, open questions, re-entry criteria

- **Control-subset creep:** the first AppKit control whose real
  implementation is layer-backed or `layer`-visible (§5 rule 5) will
  arrive as "just one more stub". Price it with the §5 diagnostic log;
  do not admit it by quietly enabling layers for everyone.
- **Open:** does the agreed minimal-app corpus need any control with a
  guest-visible layer, or is plain text/rect/button drawing enough?
  Does headless pixel-testing need any surface readback beyond the
  host-side capture in §6? (Expected answer: no.)
- **Re-entry (post-v1, in order):** (1) guest ObjC runtime + object
  proxies from `17` §6.2 — a prerequisite for any guest `CALayer`;
  (2) broker-owned native layer trees with schema-level IPC from
  `17` §6.3; (3) only then, Metal drawables/shader ingestion as a
  separate spike. Layer-hosting a remote tree needs, additionally, a
  truthful process-identity story for the CA server (`17` §5) and stays
  last. Until a gate is passed, §4 stands unchanged.

**One-line rule:** *in v1 the host owns the only surface (the window's
`IOSurface` backing store), the guest owns no layer and presents no
drawable — layer-backed is off, and anything that needs it fails loudly
instead of drawing nothing.*
