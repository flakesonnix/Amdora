# 18 — AppKit: `NSTextField` labels, text system, fonts

**Verdict up front:**

- **Do not reimplement text layout.** `tl` runs in-process on an Intel
  (x86_64) host — see `src/tl.c` (`tl_host_call*` marshals AAPCS64 →
  SysV) — so the host's native x86_64 AppKit is directly callable from
  C wrappers. An `NSTextField` label is a **host `NSTextField` owned by
  a translator proxy record**, created/drawn by host AppKit and its
  cell/CoreText stack. This instantiates the proxy model of
  `agents/17-frameworks-gui.md` §6.2 in-process; the §6.3 out-of-process
  broker is *not* needed for this layer because host and guest already
  share one process (doc 17 was written arch-neutrally; the built
  translator is arm64-guest-on-x86_64-host).
- **Phase 1 is static labels only**: non-editable, non-selectable,
  no field editor, no IME, no delegate callbacks firing. That scope
  avoids almost the entire AppKit text system (below, §4).
- **Empty window first** (§7): window-on-screen with inert
  `NSTextField` proxies accepting messages is a separate, earlier
  milestone than one rendered glyph. Do not gate the window milestone
  on fonts, CoreText, or attributed strings.

Assumed prerequisites (sibling `agents-app/` docs): guest ObjC runtime
(class registration, `objc_msgSend` dispatch hooks, alloc/retain/
release, autorelease pools), `NSApplication`/`NSWindow`/`NSView`
run-loop and window ownership, `NSString`/`NSAttributedString`/
`NSDictionary` proxies, `NSFont`/`NSColor` proxies, `NSResponder`
chain. This doc specifies only the `NSTextField`-specific surface and
its contracts with those layers.

---

## 1. What a label actually is

Class chain: `NSTextField : NSControl : NSView : NSResponder :
NSObject`, with an `NSTextFieldCell : NSCell` doing the drawing.
Three guest-visible creation patterns cover essentially all labels:

| # | Pattern | Phase |
|---|---------|-------|
| 1 | `[NSTextField labelWithString:@"Hello"]` (10.10+ factory; also `wrappingLabelWithString:` 10.11+) — autoreleased, non-editable/non-selectable, borderless, transparent background | 1 |
| 2 | `[[NSTextField alloc] initWithFrame:r]` then `setStringValue:`/`setBezeled:NO`/`setDrawsBackground:NO`/`setEditable:NO`/`setSelectable:NO` | 1 |
| 3 | `initWithCoder:` unarchived from a nib/storyboard | deferred (§7) |

Swift spellings (`NSTextField(labelWithString:)`,
`NSTextField.wrappingLabel`) lower to the same selectors
(`labelWithString:`, `stringValue`); no Swift-specific work here
beyond the bridges the Swift/NSString layers already provide.

Drawing is then unremarkable, by design: the wrapper forwards
`setStringValue:` etc. to the host field, AppKit marks it
needsDisplay, and on the next run-loop turn the **host**
`NSTextFieldCell` draws via CoreText into the host window. The
translator never shapes, kerns, or rasterizes anything in Phase 1.
Consequences inherited for free: shaping/ligatures/complex-script
bidi, emoji grapheme handling, font fallback, Retina backing scale,
truncation ellipsis glyphs. Consequences also inherited: any
host-vs-guest font-availability difference (§5).

The one drawing case Phase 1 does **not** support is a guest
subclass overriding `drawRect:` (or `textColor`/`cell` customization
beyond plain properties). Host AppKit calling back into a guest IMP
needs a host→interpreter callback trampoline that does not exist
today (`tl.c` fails loudly on a PC outside guest memory). Behaviour
until that lands: log once per class, draw with the host default
cell, document the divergence. See §7.

## 2. Proxy record and dispatch contract

Guest-visible objects are translator-owned proxy records stored
against the guest `id`; host objects are retained host ids. Raw guest
pointers are never handed to host AppKit (guest `isa` values are
meaningless to the host runtime — doc 17 §3.2), and raw host pointers
are never returned to guest code except through a reverse-mapped
guest proxy.

```c
typedef struct TLTextFieldProxy {
    uint64_t guest_id;          /* guest heap address of the proxy object */
    id       host_field;        /* retained host NSTextField* */
    char    *utf8_snapshot;     /* last setStringValue: payload (copy) */
    size_t   utf8_len;
    int      stubbed_drawrect;  /* guest subclass overrides drawRect: */
    /* Phase 3 additions live here: delegate proxy, is_editable, ... */
} TLTextFieldProxy;
```

Reverse map `host_field → guest_id` is kept so getters
(`attributedStringValue`, `cell`, `font`, `stringValue`) return the
*same* guest proxy on repeated calls — guest code legitimately
compares pointers.

Records are created at the factory/`initWithFrame:` dispatch hook:
the wrapper builds the host field (see §3 for the struct-by-value
problem), stores the record, and returns the guest proxy. Lifetime:
guest `release` → host `release`; pool drain releasing an
autoreleased proxy (`labelWithString:`) must cascade the same way.
Weak-reference zeroing and host-initiated dealloc invalidating the
reverse map are the runtime doc's problem; this layer only requires
that invalidation removes the reverse entry so a later host object
reusing the address cannot alias a dead proxy.

**Threading.** Host AppKit calls happen on the host main thread
only. The `NSApplication` layer must own the arrangement by which
the interpreter's main thread *is* that thread (or marshal to it);
in Phase 1, a guest message reaching a text-field wrapper off the
main thread is a loud, named diagnostic, not a silent queue-and-hope
(GCD itself is not yet supported — README). Snapshot-only getters
(`utf8_snapshot`) are the sole exception permitted off-main.

## 3. ABI: why generic trampolines are not enough

`tl_host_call*` forwards GP/FP registers only; struct-by-value is
explicitly unsupported (README §"Not yet"). `NSTextField` is full of
it, and arm64 vs x86_64 classify the same structs differently:

| Type | arm64 guest (AAPCS64) | x86_64 host (SysV) | Where it bites |
|------|----------------------|--------------------|----------------|
| `NSRect`/`NSSize`/`NSPoint` (2–4 doubles, HFA) | FP registers `v0…v3`; returns via `x8` indirect pointer | MEMORY/stack (32 B > 16 B); returns via hidden pointer | `initWithFrame:`, `frame`/`bounds` get/set, `intrinsicContentSize`, `sizeToFit` internals |
| `NSInteger` enums (`NSTextAlignment`, `NSLineBreakMode`) | `xN` | `rdi…` | `setAlignment:`, `setLineBreakMode:` — pass-through |
| `BOOL` | low byte of `xN` | low byte of register | `setEditable:` etc. — read low byte only |

So every `NSTextField` selector gets a **dedicated C wrapper**
registered in the selector dispatch table with its type encoding
(from the runtime layer), which:

1. extracts HFA doubles from guest `v0…v3` (or the `x8` buffer for
   struct returns) into a host `NSRect`/`NSSize` on the wrapper's
   host stack — bit-exact IEEE-754 doubles, no conversion;
2. translates each `id` argument guest-proxy → host object (§6 for
   strings, §5 for fonts) by record lookup, never by pointer cast;
3. calls the host method via host `objc_msgSend` variants with the
   correct signature (`fpret`/`stret` as the encoding dictates);
4. writes struct results back to the guest `x8` buffer and returns
   reverse-mapped guest proxies for object results.

Plausible-return rule for unsupported selectors (doc 17 §7 extends
here): stored-and-ignored with a once-per-selector log under
`TL_TRACE_APPKIT=1`, returning `nil`/`NO`/zero-rect/zero-size as the
encoding dictates — a label that logs `setMaximumNumberOfLines:`
and keeps drawing must not kill the interpreter (exit 126) for it.
Selectors whose return value steers guest control flow *and* have no
plausible default still trap by name (class + selector), feeding the
stub-coverage report.

## 4. The text system: what Phase 1 deliberately avoids

`NSTextField` sits on three nested systems. Only the outermost is a
label:

| Layer | Label (Phase 1) | Editable field (Phase 3) |
|-------|-----------------|--------------------------|
| `NSTextFieldCell` layout/draw | ✅ host's, via proxy | ✅ same |
| Field editor (`NSText`/`NSTextView` borrowed from the window's field editor mechanism) | ❌ never installed in label mode | needed for keystrokes, selection, marked text |
| Layout manager / glyph storage (`NSLayoutManager`, `NSTextStorage`) | internal to host cell drawing; translator never touches it | needed for guest-visible selection ranges, undo, IME |

So Phase 1 support means: the host field is *never* made editable or
selectable (`setEditable:YES`/`setSelectable:YES` are recorded in
the proxy and logged "deferred", host field left in label
configuration). Consequences, all deferred together: delegate
callbacks (`control:textView:doCommandBySelector:`,
`controlTextDidChange:`…), `currentEditor`, selection APIs,
undo-manager typing, spell-check, drag-and-drop of text, IME marked
text. A guest app that sets a delegate in Phase 1 gets a stored
delegate that simply never fires — document this rather than
pretend otherwise; nothing in a `labelWithString:` app depends on it.

Direct CoreText use by guest code (`CTLineCreateWithAttributedString`,
`CTFontCreateWithName`, `CGContextSetFont…`) is likewise deferred:
those are C entry points whose `CTFontRef`/`CTLineRef` are host
objects guest code would hold as bare pointers. Phase 1 stubs them
loudly; all Phase-1 text reaches CoreText *through* the host cell.
Revisit only if the corpus shows guest apps drawing text themselves
(Phase 4, §7).

## 5. Fonts (CoreText via `NSFont`)

**Rule: capture at creation, query the host thereafter.** The
`NSFont` proxy layer (sibling doc) intercepts the factories —
`systemFontOfSize:`, `systemFontOfSize:weight:`,
`boldSystemFontOfSize:`, `labelFontOfSize:`, `fontWithName:size:`,
`monospacedSystemFontOfSize:weight:` — and records
`{requested_name, requested_size, weight/trait}` alongside the
retained host `NSFont*` it creates via the same factory on the host
side. `NSTextField` wrappers then only translate `NSFont` proxy →
host font; they never parse a guest font object.

Why capture instead of re-deriving: `systemFontOfSize:weight:`
encodes weight in the font's descriptor traits, not recoverably in
`fontName` (e.g. `.AppleSystemUIFont` family names); and a font the
guest asked for by name may legitimately be substituted (§below).
Getter rule: `-[field font]` answers from the **host** font's
`fontName`/`pointSize` (truthful about what is drawn); the record's
requested values exist for logging and for reproducing weight when
the font is re-set elsewhere.

Failure/fallback chain, in order, each step logged once per font:

1. Host factory with the recorded name+size (+weight). `fontWithName:
   size:` returning `nil` means the named font is absent on this
   host — do not propagate `nil` into `setFont:` (host AppKit raises
   on a nil font in several paths).
2. Substitute `systemFontOfSize:` at the requested point size
   (size is the property guest layout most often depends on).
3. Size ≤ 0 or unrecorded: host default label font.

Point sizes are points on both arches; the host window's backing
scale factor handles Retina. No scaling translation is performed —
a guest hardcoding pixel-ish frames gets exactly what the same code
gets natively. Composite/emoji fonts, e.g. a guest requesting a
family whose emoji glyphs come from a fallback font, work because
the host cell and CoreText do fallback; the translator adds nothing.

`maximumNumberOfLines`, `lineBreakMode`, `preferredMaxLayoutWidth`,
`wrappingLabel` sizing: supported in Phase 2 through host properties
once the field is in a host window (`sizeToFit` forces a host layout
pass — therefore main-thread only, and only meaningful after
`addSubview:`; before that it answers from the snapshot's UTF-8
length with the recorded font's metrics, or zero if unknown).

## 6. Strings: `@"…"` literals and attributed strings

### 6.1 Constant-string literals

A guest `@"Hello"` is **not** a `char*`. Clang emits a static
constant-string struct in the guest image (modern layout:
`{ isa, flags, const char *cString, uint64_t length }`, UTF-8 bytes
in `__cstring`, `isa` → the guest-registered `NSConstantString`
class), slid to its guest VA. The `isa` is a guest-runtime class;
the host runtime would misread the header. The `NSString` layer
therefore owns literal translation; this doc fixes the contract
`NSTextField` relies on:

`tl_nsstring_host_for(guest_ptr)` → retained host `NSString*`:

1. Look up the proxy record by guest address. Hit → return its host
   string. (Constant strings are immutable and statically stored,
   so a cache entry keyed by literal address is valid for the whole
   run; heap strings cache by guest `id` and must be invalidated on
   guest release — the `NSString` doc owns that split.)
2. Miss → verify `isa` is the guest constant-string class and the
   pointer lies in a registered read-only guest mapping; read
   `flags`/`cString`/`length` from guest memory with bounds checks
   against the containing mapping (never an unbounded scan).
3. Byte length: prefer the header `length` when `flags` indicates a
   C string, clamped to the mapping end and cross-checked against a
   bounded NUL scan; `length` is a **UTF-8 byte count** — it is
   never an `NSRange` length (§6.2).
4. Build the host string with
   `stringWithCString:encoding:NSUTF8StringEncoding` (or
   `initWithBytes:length:encoding:`), store the record, return it.

The same path serves every literal that reaches a label: the text
itself, `stringWithFormat:` format strings, placeholder strings,
font-name literals, and attribute-dictionary keys. Custom
`-fconstant-string-class` binaries and literals whose `flags` are
neither of the known forms fail loudly by name — do not guess a
layout.

### 6.2 Attributed strings

Guest construction reaches `NSTextField` already decomposed — the
dictionary literal `@{NSFontAttributeName: f, …}` is materialized by
guest code calling host-intercepted `NSDictionary` factories, and
each value (`NSFont`, `NSColor`, `NSParagraphStyle`, `NSNumber`)
arrives as a proxy with a host counterpart. Two supported shapes:

| Shape | Phase-1 handling |
|-------|------------------|
| `initWithString:attributes:` / `string:attributes:` | Foundation layer guarantees the guest `NSAttributedString` proxy carries a ready host counterpart; `setAttributedStringValue:` just retains + forwards it |
| Mutations afterwards (`addAttribute:value:range:`, `replaceCharactersInRange:withString:`, appends) | Phase 2: replay from the proxy's run snapshot (below) |

Run snapshot (maintained by the `NSAttributedString` layer, consumed
here as the rebuild fallback): for each run, `{range, [(key, value-proxy)]}`,
copied at mutation time because guest code may release/mutate the
source immediately after `setAttributedStringValue:`. Rebuild
translates keys (guest literals such as `NSFontAttributeName` —
value `@"NSFont"` — resolve through §6.1 to the host constants) and
values by proxy type: font → §5 record's host font; color →
`NSColor` proxy's host components; paragraph style → host copy of
the recorded style properties; number/string → §6.1/host value.
Unknown attribute keys: **drop + log**, do not forward — host
drawing ignores unknown attributes, but Objective-C exceptions from
unrecognized *values* are a real crash vector that dropping avoids.

**Range units (the classic bug):** `NSRange` locations/lengths are
UTF-16 code units in both guest and host `NSString` semantics, so
guest ranges over an identically-decoded string pass through
unchanged; but any range the translator *derives* from §6.1's UTF-8
byte length must be recomputed by decoding to UTF-16 count first.
An emoji in a label is the fixture that catches this (§8).

Sync rule: after `setAttributedStringValue:`, host `stringValue`
reflects the attributed plain text; guest getters are answered from
the host field through the reverse map, so `label.stringValue` and
`label.attributedStringValue.string` agree without translator-side
bookkeeping. In the pre-host Phase 0 (§7) the snapshot in
`TLTextFieldProxy` is the only truth and getters answer from it.

## 7. Phasing: empty window first

| Phase | Deliverable | Explicitly still deferred |
|-------|-------------|---------------------------|
| **0 — empty window** | `NSWindow` on screen, event loop turning, closable; `NSTextField` class registered in the guest runtime; `labelWithString:`/`initWithFrame:`/`setStringValue:`/`setFrame:` accepted against snapshot-only proxies — **no host field, no pixels required** | everything visual |
| **1 — static label** | Host field per proxy; `stringValue`, `font`, `textColor`, `alignment`, `backgroundColor`/`drawsBackground`, `bezeled`/`bordered`, `frame`, `hidden`, `alphaValue`; `addSubview:` displays text via host cell. Patterns 1–2 (§1) | editable/selectable, delegate firing, attributed strings beyond plain, autolayout constraints (host field has a fixed frame) |
| **2 — attributed + sizing** | `attributedStringValue:` (§6.2 incl. mutation replay), `lineBreakMode`/truncation, `maximumNumberOfLines`, `sizeToFit`/`intrinsicContentSize` post-`addSubview:`, `placeholderString`/`placeholderAttributedString`, accessibility label from `stringValue` | field editor, nib loading |
| **3 — editable field** | Field editor install, delegate callbacks, selection/marked text/undo, `control:textView:` command handling | — |
| **4 — exotic** | Guest `drawRect:` subclass callbacks (host→interpreter trampoline), direct CoreText/CG text drawing, `initWithCoder:` nib labels, constraint-driven sizing, bindings | — |

Phase 0 is the discipline doc 17 §6.1 demands ("never a black
window" — here inverted: never let text machinery block proving
the window/run-loop path). In Phase 0 a `setStringValue:` that only
writes the snapshot is a *success*, and the fixture asserts the
snapshot, not a screenshot.

Each phase's deferred items follow §3's rule: recorded in the proxy
where state is cheap (`is_editable`, delegate), logged once, answered
with the plausible default. Nothing deferred may crash the
interpreter or silently alter Phase-1 behaviour.

## 8. Verification fixtures

Host-side assertions read the host field through the wrapper's own
record (no screenshot needed for Phases 0–1); screenshot/OCR is a
Phase-1 smoke test only.

| Fixture | Asserts |
|---------|---------|
| `empty_window` | Phase 0: window visible/closable; `labelWithString:@"Hello"` + `setFrame:` accepted; snapshot = `Hello`; process exits cleanly on close |
| `hello_label` | Phase 1: host field `stringValue` == `Hello`, `isEditable/isSelectable` false, frame doubles bit-equal to guest `NSMakeRect` args (HFA path) |
| `format_label` | `[NSString stringWithFormat:@"%lld items", 42]` (or `%.1f`) → label shows `42 items`; literal-format path §6.1 exercised |
| `font_label` | `boldSystemFontOfSize:18` → host font `pointSize` 18, weight trait recorded; missing-name font `@"NoSuchFamily-42"` → logged fallback, size preserved, no nil-font crash |
| `attributed_label` | §6.2: red 24 pt run over `@"Hi"` only — host attributed string attribute ranges correct, plain `stringValue` == full text |
| `emoji_label` | `@"a😀b"` with attribute on the emoji: UTF-16 range length 2, not UTF-8 byte length 4 / scalar count 1 |
| `long_label` | 200-char literal in small frame + `NSLineBreakByTruncatingTail`: no crash, host cell truncates; `sizeToFit` after `addSubview:` returns height ≥ one line |
| `editable_label` (negative) | `setEditable:YES` → Phase-1 log "deferred", field stays non-editable, app continues; becomes the Phase-3 fixture |

## 9. Risks and open questions

- **Subclass callbacks are the cliff edge.** `drawRect:` overrides,
  custom `NSTextFieldCell` subclasses, and field-editor delegate
  methods all need host→guest calls. Until a callback trampoline
  exists, Phase-1 divergence (host-default drawing) must stay
  documented per-class in the log, never silent.
- **Font substitution is visible divergence.** A guest app layout
  tuned to a font absent on the Intel host will wrap/truncate

  differently. Log substitutions prominently; do not attempt metric
  emulation.
- **Weight/trait fidelity.** If the `NSFont` layer's capture misses
  a factory (e.g. descriptor-based creation), `setFont:` replays
  will lose weight. The capture list in §5 is the contract — new
  factories join it there, not ad hoc in this layer.
- **Open:** does any Phase-1-corpus app read `label.cell` and send
  it messages (needs an `NSTextFieldCell` proxy sooner)? Does
  `wrappingLabelWithString:` appear without autolayout constraints
  to size it (fixed-frame fallback may make wrapping labels clip)?
  Both are corpus questions for the integration doc; neither blocks
  Phase 0.

**One-line scope:** *Phase 0 proves an empty window with inert
`NSTextField` proxies; Phase 1 renders static labels by proxying to
host `NSTextField`s and letting host CoreText do all the drawing —
the translator's text system is a snapshot, a reverse map, and a
struct-by-value wrapper, nothing more.*
