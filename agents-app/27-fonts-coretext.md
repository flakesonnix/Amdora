# 27 — Fonts & CoreText: Text Rendering When Host AppKit Draws a Guest NSTextField

**Verdict up front:**

- **All real text rendering happens in the native broker process, never in the
  guest.** The guest holds only a proxy for its `NSTextField`, its `NSString`,
  and its `NSFont`. The broker (a native-architecture helper, §6.3 of
  `agents/17-frameworks-gui.md`) owns the real AppKit objects, so AppKit →
  CoreText → CoreGraphics → WindowServer is an entirely host-native pipeline
  that the x86_64-host/arm64-guest translation never has to call across the
  ABI boundary.
- **Fonts available to the guest are exactly the fonts available to the broker
  process** — same user session, same font domains, same `fontd` — plus any
  font files the broker explicitly registers from the guest bundle. A guest
  font *name* is just a string that crosses IPC; the broker resolves it, and
  every substitution CoreText silently performs must be detected and reported
  back, or guest-side layout assumptions break invisibly.
- **Font smoothing is graphics-context state owned by the broker's drawing
  context, not a property of any font, string, or guest process.** It changes
  glyph rasterization (stem weight), never advance widths or line layout.
- **Retina backing scale affects rasterization resolution, not layout.**
  Layout and measurement travel as points; pixels only exist at draw time.
  Every bitmap the broker produces for the guest must carry the
  `backingScaleFactor` it was rendered at, and every source of pixel data
  must be converted with the `convert*ToBacking:` APIs — never an assumed ×2.

---

## 1. The rendering path: guest proxy → broker AppKit → CoreText

### 1.1 What crosses the boundary, and what never does

When interpreted guest code runs the moral equivalent of

```objc
NSTextField *f = [NSTextField labelWithString:@"Hello"];   // conceptually
[f setFont:[NSFont fontWithName:@"Helvetica-Bold" size:13]];
[f setFrameSize:NSMakeSize(120, 20)];
[window.contentView addSubview:f];
```

nothing in that sequence executes in the guest process beyond the translator
environment dispatching proxy messages to the broker. The object graph that
matters is entirely broker-side:

```
guest (arm64, interpreted)                broker (native arch, AppKit)
────────────────────────────              ─────────────────────────────
NSTextField proxy  ──create(fieldID,
  frame points)─────────────────────────► real NSTextField in broker
NSString proxy     ──setStringValue(
  UTF-16 units)─────────────────────────► host NSString (fresh copy)
NSFont proxy       ──setFont(descriptor)► resolved host NSFont
                    ◄── async events ────  field editor edits, backing-
                                           scale changes, draw callbacks
```

Three rules follow from the proxy model (Agent 17 §3.2: no object layout is
shared between the two runtimes):

1. **A guest `NSString` pointer is never handed to host AppKit.** Guest
   strings have guest-runtime object layouts (`isa`, inline/substring storage,
   guest heap addresses). The broker materializes a *new* host `NSString`
   from transported character data. The transport unit is UTF-16 code units
   plus a length **in UTF-16 units** — matching ObjC semantics, where
   `NSString.length` and `NSRange` locations count UTF-16 units, not glyphs
   or Unicode scalar values. Both sides therefore agree on range arithmetic
   with no conversion layer.
2. **An `NSAttributedString` crosses as data, not as an object.** The broker
   needs, per run: UTF-16 range, and a serialized attribute dictionary —
   font descriptor (§2.3), foreground/background color, kern, ligature,
   underline/strikethrough style, baseline offset, stroke. Anything not in
   that schema either fails loudly at the proxy stub or is dropped with a
   logged warning; silently dropping an attribute is how "the text looks
   almost right" bugs are born.
3. **Drawing is asynchronous and happens on the broker's main thread.** The
   guest's `setStringValue:` returns after the broker has stored the string,
   not after pixels exist. If guest code immediately asks for the field's
   fitting size, the proxy must force layout in the broker
   (`[field layoutSubtreeIfNeeded]` / cell sizing) before replying — otherwise
   the reply describes a stale, zero-sized, or pre-edit layout.

### 1.2 Inside the broker: the actual text pipeline

```
NSTextField ──drawRect:──► NSTextFieldCell
                              │ string + attributes + font
                              ▼
                         field editor (NSTextView)
                              │ needs display / marked text / IME
                              ▼
                         NSLayoutManager ──typesetting──► CTLine / CTRun
                              │                              (CoreText shaping,
                              ▼                               fallback, bidi)
                         CoreGraphics rasterizes glyphs
                         into the window backing store
                              ▼
                         IOSurface → WindowServer composites
```

- **Shaping is CoreText's job, broker-side only.** `CTLine` creation breaks
  the string into runs by script, applies ligatures, kerning, bidi reordering,
  complex-script joining, and font fallback (§2.5). The guest stub must never
  approximate this with its own shaping code (no bundled HarfBuzz/FreeType
  stand-in): approximations diverge from AppKit in exactly the cases —
  Arabic joining, Indic reordering, emoji sequences — where tests are hardest
  to write.
- **The field editor is a host object too.** When the user clicks into a
  guest-created field, the editing session (`NSTextView` + IME marked text,
  spell-check underlines from the host's linguistic stack) lives in the
  broker. Guest delegate callbacks (`controlTextDidChange:` and friends)
  arrive over IPC as typed events carrying the *current host string copied
  back* in UTF-16 — never a reference to the host string.
- **Re-entrancy is the price.** A guest subclass overriding `drawRect:` gets
  called *by host AppKit* during a broker draw. The broker must trampoline
  into the interpreter, run guest code with a broker `CGContext` made current
  (and its smoothing/antialiasing state set per §3.3), and restore state
  afterwards. Every such crossing is a place where §3 and §4 state can leak
  from one guest draw into another if save/restore is sloppy.

### 1.3 Dependency inventory

| Layer | Runs where | Failure mode if absent/wrong |
|---|---|---|
| AppKit + `NSTextField`/`NSLayoutManager` | Broker (native slice, dyld cache) | No window, no field editor; guest messages have nowhere to land |
| CoreText (`CTFont`, `CTLine`, `CTRun`) | Broker | No shaping, no fallback; text is unusable beyond Latin-1 |
| CoreGraphics/Quartz (glyph raster, context state) | Broker | Smoothing/AA flags (§3) and effective pixel size (§4) are whatever the context defaults to |
| Per-user `fontd` + font caches (`/System/Library/Frameworks/ApplicationServices.framework/Frameworks/ATS.framework/Support/fontd` on this host) | System, keyed to the login session | Font enumeration/resolution silently degrades to system fonts only; user-installed fonts invisible |
| Font files: `/System/Library/Fonts`, `/Library/Fonts`, `~/Library/Fonts`, guest bundle + registered data fonts | Read by broker/fontd | §2 domains; missing font → substitution |
| WindowServer connection (SkyLight) | Broker process identity | Broker cannot present windows at all (Agent 17 §5); text draws into nothing |

Nothing in this table is loadable into the guest world: the host slices are
the host's architecture, and a guest import of e.g. `CTFontCreateWithName`
binds to a *proxy stub*, never to a dlsym'd host CoreText in the interpreter
process.

---

## 2. Fonts available to a non-native process

### 2.1 Availability is a property of the broker's identity, not the guest's

The guest process is non-native; it has no font rights of its own. Every
font question it asks (`availableFontFamilies`, `[NSFont fontWithName:]`,
`CTFontManagerCopyAvailablePostScriptNames`) is answered by the broker from
the broker's own font environment. That environment is determined by three
things, all of which the broker design must pin down explicitly:

1. **Session.** The broker must run in the same Aqua login session as the
   user who launched `tl-run` from a terminal. Launched that way, it talks to
   the same per-user `fontd` agent as every other app in the session and sees
   the full font set. A broker detached by `launchd` as a daemon, run over
   SSH without a GUI session, or run as root sees a reduced set (system and
   computer fonts; the user's fonts are absent) and its WindowServer
   connection fails anyway. *Test consequence:* "works in Terminal.app,
   missing fonts under cron/SSH" is an environment bug, not a translation bug.
2. **Process registration scopes.** `CTFontManager` registration scopes
   (SDK: `CTFontManager.h`) are:
   - `kCTFontManagerScopeProcess` — available to the current process only;
   - `kCTFontManagerScopeSession`/`…User` (persistent) — available session-
     wide, and for the persistent scope across sessions.
   The broker must register guest-supplied fonts at **process scope only**
   (§2.4). Session/persistent registration would leak one guest's fonts into
   every other process on the machine, under the broker's identity, until
   explicitly unregistered — a correctness and licensing problem, not a
   convenience.
3. **Sandboxing.** If the broker is itself sandboxed, persistent font
   installation and some font-file access are restricted to its container;
   system/user fonts remain readable. The broker should run unsandboxed (it
   is a local helper) or the limitation must be documented as "guest fonts
   limited to system set." Do not discover this in the field.

### 2.2 Enumeration: proxied, cached, invalidated

Guest enumeration calls map to broker calls (`NSFontManager.availableFontFamilies`,
`availableMembersOfFontFamily:`, `CTFontManagerCopyAvailableFontFamilyNames` /
`…PostScriptNames` / `…FontURLs`). Broker-side enumeration is cheap because
`fontd` caches it; the expensive part is shipping thousands of names over IPC.
Policy:

- Cache the snapshot in the broker keyed by a generation counter; re-query
  `fontd` only when the guest opens a font panel or explicitly re-asks.
  Users install fonts while apps run; a cache frozen at broker start is wrong
  in the same way a frozen `NSFontManager` would be wrong natively.
- Transport names as UTF-16 (family names are routinely non-ASCII). Page or
  chunk large lists; never require the guest to receive one unbounded IPC
  message.

### 2.3 Font creation: descriptors cross, fonts don't

A guest `NSFont` object cannot cross; a **descriptor** does:

| Field | Source API | Notes |
|---|---|---|
| PostScript name **or** family + traits | `fontWithName:size:`, `fontWithFamily:traits:weight:size:` | PS name is unambiguous; family-only requests are matching requests, resolved broker-side |
| Point size (`CGFloat`) | `NSFont.pointSize` | Points, never pixels (§4) |
| Symbolic traits (bold/italic/condensed/…) | `NSFontTraitMask` | Bit mask survives IPC trivially |
| Weight / width | `NSFontDescriptor` traits, `NSFontWeight` | Weight is a continuous-ish value (−1…1 space), not an enum — transport as float |
| Variation axes | `NSFontDescriptor` attribute dict (`kCTFontVariationAttribute`) | `'wght'`, `'wdth'`, `'opsz'`, … — a variable font collapsed to a named instance changes metrics; carry the axis dictionary whole |
| Feature settings | `kCTFontFeatureSettingsAttribute` | Ligature/stylistic alternates guests toggle via descriptors |
| Matrix | `NSFontDescriptor` matrix | Rare; include or reject loudly |

Broker resolution then verifies what actually happened:

```objc
NSFont *resolved = [NSFont fontWithName:requestedPSName size:size];
NSString *actual = resolved.fontName;   // [resolved CTFont] PS name
if (![actual isEqualToString:requestedPSName]) { /* substitution occurred */ }
```

**Substitution detection is mandatory.** CoreText/AppKit never fail on a
missing font — they substitute (last-resort/system font) and carry on. A
guest that asked for a missing font and then measures with its assumed
metrics will wrap, truncate, and clip differently from what's on screen, with
no error anywhere. The broker must log every substitution (requested vs.
actual) and include a `substituted: BOOL + actualName` flag in the reply to
the guest font-creation stub, so the guest `NSFont` proxy can report the
*resolved* name when guest code asks `font.fontName`, and test fixtures can
assert on substitution instead of discovering it visually. The same check
applies to trait synthesis: asking for Helvetica-BoldItalic and silently
getting a synthesized oblique of Helvetica-Bold is a substitution too.

### 2.4 Guest-bundled fonts: registered, never assumed

A guest `.app` that ships fonts (`Contents/Resources/Fonts/…`, or the
`ATSApplicationFontsPath`/`UIAppFonts` Info.plist entries) gets **none** of
that for free: bundle font discovery is keyed to the *host application's*
bundle, and the host application is the broker, whose plist points at the
broker's own resources. Per guest launch the broker must therefore:

1. Enumerate the guest bundle's font URLs (fonts directory + plist-declared
   paths; `.ttf`/`.otf`/`.ttc`/`.otc` — a collection registers all its faces).
2. `CTFontManagerRegisterFontsForURL(url, kCTFontManagerScopeProcess, …)`
   for each, **before** answering the guest's first font query. Registration
   failure (corrupt file, duplicate PostScript name from another guest or a
   system font) is reported per-font, not fatal to the session.
3. Unregister (`CTFontManagerUnregisterFontsForURL`) at guest-session end,
   and treat broker-per-guest-process (broker lifetime == one `tl-run`
   invocation, matching Agent 17's broker model) as the isolation boundary.
   A shared long-lived broker serving guests sequentially *will* leak name
   collisions between them unless unregister is perfect.

Data-backed fonts (guest embeds font bytes, `CTFontManagerRegisterFontsForData`)
follow the same rule with bytes transported over IPC — with a size cap, and
the broker must keep the `CFData` alive exactly as long as the guest font
proxy lives. Registration scopes and lifetimes are identical in spirit; only
the transport differs.

### 2.5 Fallback cascades, scripts, and emoji

CoreText's automatic font fallback (cascade list, per-character script
matching, color-emoji selection) happens entirely in the broker and is a
*feature*: the guest stub does zero shaping. Two consequences to document:

- **Metrics the guest pre-computes are best-effort.** If guest code measures
  `"日本語テスト"` with its assumed Latin font's advances, it will be wrong;
  only broker-measured `sizeToFit` / `fittingSize` / `cell` metrics (points,
  §4) are authoritative. Proxy stubs for measurement selectors must route to
  the broker, never compute locally.
- **Emoji color fonts expose scale directly** (§4.4): bitmap strikes are
  chosen for the effective pixel size, so a wrong backing scale doesn't just
  blur emoji, it selects visibly wrong strikes.

---

## 3. Font smoothing

### 3.1 Three different knobs that are routinely conflated

CoreGraphics exposes, per context (SDK: `CGContext.h`):

| API | Effect |
|---|---|
| `CGContextSetShouldAntialias` (+ `CGContextSetAllowsAntialiasing`) | Glyph anti-aliasing on/off at all. Off = aliased, jagged glyphs |
| `CGContextSetShouldSmoothFonts` (+ `CGContextSetAllowsFontSmoothing`) | **Font smoothing**: when AA is on, stems are darkened/emboldened (grayscale smoothing). Requires AA on and both the graphics-state flag and the context-allows flag |
| `CGContextSetShouldSubpixelPositionFonts` (+ `CGContextSetAllowsFontSubpixelPositioning`) | Glyphs may sit at fractional *device-pixel* positions vs. snapped to integer pixel boundaries |

Note what is **not** here: LCD subpixel (RGB-stripe) anti-aliasing. Modern
macOS uses grayscale AA plus smoothing on all displays including Retina;
there is no ClearType-style per-subpixel coverage to emulate or transport.

### 3.2 Who owns the setting

Smoothing belongs to the **graphics context AppKit creates for the window**,
seeded from the user's `NSGlobalDomain` preferences (`AppleFontSmoothing`
strength, and related text-antialiasing threshold defaults) when the context
is created. Consequences for the broker:

- The broker inherits the logged-in user's smoothing preference — correct,
  native behavior — **unless** the broker ships its own default for
  `AppleFontSmoothing` in its bundle domain, in which case it silently
  overrides the user for every guest. The broker must not set smoothing
  defaults of its own.
- Preference changes are picked up by *new* contexts/windows, not
  retroactively. A user toggling smoothing while a guest runs expects no
  live change (same as in a native app); fixtures must not assert otherwise.
- Smoothing is **not** a font property, not a string property, and not
  per-guest-process state. There is one broker context per window; two guests
  cannot hold different smoothing opinions in the same window except by
  switching context state per draw (§3.3).

### 3.3 Guest requests to change smoothing

Guest code that calls `CGContextSetShouldSmoothFonts` on "its" context is
really calling it on a context the broker created for a guest `drawRect:`
callback or an offscreen bitmap. The proxy layer therefore:

1. Sets the requested flags on `NSGraphicsContext.currentContext` (or the
   created bitmap context) before invoking the guest draw trampoline.
2. Saves/restores graphics state around the callback so one guest's
   smoothing-off draw does not leak into AppKit's next cell draw.
3. Treats guest `NSUserDefaults` writes to `AppleFontSmoothing` as
   guest-world data only — never forwarding them into the broker's real
   defaults domain (that would change smoothing for the user's native apps).

Per-draw switching is legitimate (it's what a native app doing its own
`drawRect:` text would do); per-process persistence is not expressible and
must fail/log rather than fake.

### 3.4 What smoothing does and doesn't affect

- **Does not affect layout.** Advance widths, line height, `CTLine` metrics,
  `fittingSize` — all identical smoothed or not. A fixture asserting
  measurement equality across smoothing settings should pass; if it doesn't,
  something else (usually §4) is wrong.
- **Does affect pixels.** Stem weight is exactly the kind of difference that
  makes screenshot goldens flaky across machines with different user
  preferences. Pixel-exact fixtures must either pin smoothing explicitly in
  the broker offscreen context (`CGContextSetShouldSmoothFonts(ctx, false)`)
  or compare with a tolerance. Never generate goldens on one user's
  preference and diff them under another's.
- **Destination-dependent.** Bitmap contexts support smoothing; PDF/print
  destinations receive vector glyphs and largely ignore it. Guest code
  drawing the same field to screen and to PDF *should* produce different
  raster character — that's native behavior, not a bug to fix.

---

## 4. Retina backing scale factor

### 4.1 Points, pixels, and the three scale values

| Value | Meaning |
|---|---|
| `NSScreen.backingScaleFactor` | Pixels per point on a given screen (1.0 non-Retina, 2.0 Retina in practice — but code must not assume integer or assume 2) |
| `NSWindow.backingScaleFactor` | Scale of the backing store the window currently draws into; changes when the window moves between displays |
| `CALayer.contentsScale` | Rasterization scale for a layer-backed view (relevant when `wantsLayer` is set on the field or its container) |

All layout — frames, font point sizes, `CTLine` typographic metrics,
`NSLayoutManager` line-fragment rects — is in **points** and is invariant
under backing-scale changes. Pixels exist only inside the backing store.
Conversion goes through `convertRectToBacking:` / `convertPointToBacking:` /
`convertSizeToBacking:` (and the `…FromBacking:` inverses) on the view,
window, or screen — per the SDK headers themselves, prefer these over
reading `backingScaleFactor` and multiplying by hand.

### 4.2 Effect on text specifically

- **Effective raster size = point size × backing scale.** A 13pt field on a
  2× display rasterizes glyphs at a 26-device-pixel em. CoreText lays out in
  points, then CoreGraphics renders through the context transform, which
  includes the scale. The guest never sees any of this — correctly.
- **Glyph positioning snaps to the device grid** when subpixel positioning
  is off (§3.1): at 1× that's whole pixels, at 2× it's half-points. Line
  breaking uses fractional advances either way; only final glyph origins are
  rounded. On-screen spacing differences between 1× and 2× displays are
  therefore expected and are *not* a translation artifact.
- **No TrueType-hinting-style distortion to emulate.** macOS scales outlines
  and relies on smoothing (§3); there is no bytecode-hinting pass whose
  behavior at 1× vs 2× the broker would need to replicate. This is one place
  where "just use the host pipeline" genuinely is the whole answer.

### 4.3 Display moves and mixed-DPI desktops

When a window moves between a 1× and a 2× display, AppKit posts
`NSWindowDidChangeBackingPropertiesNotification` (userInfo carries the
previous scale). The broker must, on that event:

1. Force `needsDisplay` on the window (AppKit redraws text at the new scale
   automatically once the content is invalidated).
2. If the field (or an ancestor) is layer-backed, ensure
   `layer.contentsScale` tracks the new factor — the SDK is explicit that
   AppKit auto-updates *view backing layers* but the broker owns the
   *initial* `contentsScale` it sets and the delegate response
   (`layerContentsScale…` / `contentsScaleDidChange` path) thereafter.
3. Forward a `BackingPropertiesChanged(windowID, newScale)` event to the
   guest. Guest-cached scale-dependent data — manually sized bitmaps, pixel
   math, cached text images — is now stale, and only the guest can fix it.
   Guest queries for `[screen backingScaleFactor]` / `[window
   backingScaleFactor]` are proxied live, never answered from a creation-time
   cache.

### 4.4 The offscreen traps (where most bugs will actually occur)

The broker draws guest fields on-screen painlessly, because AppKit owns the
context. The moment the broker (or a test harness) renders offscreen, scale
mistakes produce the classic symptoms — blurry text, clipped text, half-size
text:

- **Bitmap contexts:** pixel dimensions must be points × scale, with the
  transform scaled to match *before* drawing:
  `CGContextScaleCTM(ctx, s, s)` with a `s·w × s·h` allocation. Drawing a
  120×20pt field into a 120×20px context and upscaling ×2 in the harness is
  the blurry-text bug in its purest form.
- **Layer-backed offscreen views:** set `layer.contentsScale` explicitly to
  the intended scale before the first draw; AppKit will not guess it for a
  detached view, and a default of 1.0 silently rasterizes at 1×.
- **Transport of any rendered pixels** (screenshots, bitmap dumps to the
  guest) must be tagged: `{pixelsWide, pixelsHigh, backingScaleFactor,
  pointsWide, pointsHigh}`. A guest receiving an image must be able to tell
  whether it's 1× or 2× without sniffing dimensions.
- **Screenshots/goldens:** render test fixtures at a *pinned* scale (2.0 is
  the useful default — it exercises the Retina path on every host, including
  1×-only machines) in a detached context with explicit smoothing state
  (§3.4). Never screenshot the live window on whatever display the test
  machine happens to have.

Color emoji is the canary: `Apple Color Emoji` bitmap strikes are chosen for
the effective pixel size, so a scale bug shows up in emoji sharpness even
when Latin text looks "acceptable."

---

## 5. Minimal wire protocol for text and fonts

Typed, schema-level messages only (Agent 17 §6.3) — no selectors, no pointers.

| Direction | Message | Payload |
|---|---|---|
| guest → broker | `RegisterGuestFonts` | font file URLs or data blobs, session ID (at guest launch) |
| guest → broker | `UnregisterGuestFonts` | session ID (at guest exit) |
| guest → broker | `CreateTextField` | frame (points), superview/window ID |
| guest → broker | `SetStringValue` | field ID, UTF-16 units + length |
| guest → broker | `SetAttributedString` | field ID, runs: UTF-16 range + attribute dict (§1.1) |
| guest → broker | `SetFont` | field ID, font descriptor (§2.3) |
| guest → broker | `ResolveFont` | descriptor → `{actualPSName, substituted, metrics}` |
| guest → broker | `EnumerateFonts` | page request → family/PS names |
| guest → broker | `MeasureField` | field ID → `{fittingSize (points), backingScaleFactor}` |
| guest → broker | `QueryBackingScale` | window/screen ID → live `CGFloat` |
| broker → guest | `FieldEdited` | field ID, new UTF-16 string (field-editor commit/keystroke policy per delegate proxy) |
| broker → guest | `BackingPropertiesChanged` | window ID, new scale (§4.3) |
| broker → guest | `DrawCallback` | view ID, dirty rect (points), context descriptor `{scale, smoothing/AA flags}` for the trampolined guest `drawRect:` |

Font-proxy lifetime mirrors guest refcounting at the schema level: the broker
holds the resolved host `NSFont` (and any registered data) strongly until the
guest releases its font proxy or the session ends.

---

## 6. Verification fixtures

| # | Fixture | Asserts |
|---|---|---|
| 1 | Plain label, system font, offscreen at pinned 1× and 2× | `MeasureField` fitting sizes equal in points; pixel diff vs. golden within tolerance; no 1×-upscale blur signature |
| 2 | `fontWithName:` on a deliberately missing font | Broker logs substitution; guest stub receives `substituted=true` + actual name; `font.fontName` on the proxy reports the *resolved* name |
| 3 | Guest-bundled custom font (renamed family to avoid collisions) | Unresolvable before `RegisterGuestFonts`, resolvable after; metrics change accordingly; clean again after unregister/next guest |
| 4 | Mixed-script string: CJK + Arabic (bidi) + emoji ZWJ sequence | Broker-shaped output; guest receives no shaping duties; emoji strike sharpness consistent with tagged scale |
| 5 | Smoothing forced off vs. on in a guest `drawRect:` | `MeasureField` identical; rendered pixels differ; sibling AppKit cell draws unaffected (state restored) |
| 6 | Simulated 1×→2× backing change on the broker window | `BackingPropertiesChanged` reaches guest; redraw sharp at 2×; live `QueryBackingScale` returns new value |
| 7 | User-installed font in `~/Library/Fonts` | Visible to broker launched from the Aqua session terminal; documented-absent when launched outside the session |
| 8 | Variable font with `'wght'` axis set via descriptor | Resolved instance's PS name/metrics reflect the axis value, not the default instance |

Fixtures assert on returned values (names, sizes, substitution flags, exit
codes) first and pixels second — pixel goldens alone cannot distinguish
"wrong font substituted" from "right font, wrong smoothing."

---

## 7. Risks and open questions

- **Host-OS font versions are the ground truth.** The broker renders with
  the *host's* font files and `fontd` caches. A guest built against an older
  SDK may assume older metrics; on this host (macOS 15.8.5 at time of
  writing) there is no way to render with a previous OS's fonts. Record host
  OS + font name in every golden; treat cross-OS pixel diffs as environment
  changes, not regressions.
- **One broker, one smoothing opinion per window.** Per-draw switching is
  supported (§3.3); per-guest persistent smoothing is not expressible in a
  shared window context. If a corpus guest demands it, the answer is
  separate windows/contexts per guest draw, not a faked per-process default.
- **Broker-per-guest vs. shared broker.** Font registration isolation (§2.4),
  smoothing-state leakage (§3.3), and identity attribution (Agent 17 §5) all
  argue for broker lifetime == guest session. A shared broker is an
  optimization that must re-prove isolation for fonts, contexts, and
  registration leftovers between guests.
- **Enumeration cost on huge font sets.** Fontd-backed enumeration is fast
  broker-side; IPC transfer is the bottleneck. Paging (§2.2) is in the
  protocol sketch for a reason — measure before optimizing.
- **Open:** binary/color/emoji font formats beyond system coverage, and
  downloadable Apple fonts activated through Font Book (visible via `fontd`
  once activated — confirm they enumerate through the broker's user session
  before promising corpus support for them).
- **Out of scope here:** text input-method internals, spell-checking
  lexicons, and accessibility text exposure beyond the `FieldEdited` event —
  each deserves its own agents-app entry if the brokered-GUI spike proceeds.

---

## 8. Summary

| Concern | Owner | Guest sees |
|---|---|---|
| Shaping, layout, rasterization | Broker AppKit/CoreText/CoreGraphics | Points (sizes, rects) and events |
| Font availability | Broker identity + `fontd` + explicit guest-bundle registration | Names/descriptors via proxy; substitution flags |
| Font smoothing | Broker graphics-context state (user preference by default) | Per-draw flags in `DrawCallback`; no persistent control |
| Backing scale | Broker window/layer; live-proxied value | `backingScaleFactor` on demand + change events; tagged scales on any pixels received |

The short version: **the guest never renders text.** It sends strings as
UTF-16, fonts as descriptors, and geometry as points; the broker resolves
fonts against its own session (registering guest-bundled fonts at process
scope, reporting every substitution), draws through the native CoreText
pipeline with the user's smoothing preference, and rasterizes at whatever
backing scale the window actually has. Every bug in this area will be one of
four: a substitution nobody logged, a smoothing state that leaked across a
draw callback, pixels rendered at the wrong scale offscreen, or a scale
change the guest was never told about. The protocol in §5 exists to make all
four detectable.
