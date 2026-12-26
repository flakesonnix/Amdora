# 46 — Pasteboard, Drag-and-Drop, and Services in the Minimal App

**Scope:** the *first-window* milestone only — a translated arm64 `.app`
opens one `NSWindow`, draws static content/controls, survives resize,
mouse/keyboard input, and close/quit. Compare agents-app 17 (AppKit
proxy/broker architecture) and 17-frameworks-gui §5–§6: the guest never
joins the host GUI session directly; a native broker owns host AppKit
objects and the translator speaks to it by proxy ID, never raw pointers.

**Verdict:** none of pasteboard, drag-and-drop, or Services is needed to
*show* the first window. All three are needed as **non-crashing stubs**
the moment AppKit, a nib, or ordinary view setup touches them. The only
feature that upgrades from "stub" to "needed" is plain-text pasteboard
read/write *inside the guest* — and only if the minimal window contains
editable text. Everything that crosses to the host (real `pboard`,
external drag sessions, Services-menu invocation) is deferred, because
each crosses a process/identity boundary the first window does not need.

---

## 1. Why these three are one topic

They look like three features; underneath they are the same machinery:

| Plane | Owner on a real Mac | Guest's problem |
|---|---|---|
| Pasteboard data | `pboard` daemon (per-user, shared by all apps); `NSPasteboard` is its client library | Guest `NSPasteboard` objects are guest-memory proxies. Real data lives in a host daemon keyed to the *host* process's identity, not the guest app's. |
| Drag session | WindowServer owns the session (which process is source, drag image compositing, spring-loading); the *dragging pasteboard* is stocked by the source and read by the destination via `NSDraggingInfo.draggingPasteboard` | A session is a live cross-process protocol, not a function call. The guest can be neither a real source nor a real destination without the broker translating the session event-by-event. |
| Services menu | `launchd`/LaunchServices + Apple Events (`'usrv'`), data exchanged through a (general) pasteboard; providers declared in `Info.plist` (`NSServices`) | Invocation is an Apple Event to a named port, return data comes back on a pasteboard. Both halves assume a signed, bundled, host-arch peer. |

Consequence for the minimal app: implement the *guest-local* slice
(in-memory, guest↔guest only) where it is cheap, stub the *protocol*
slice so nothing traps, and defer every host-crossing behaviour until
the broker architecture is proven on windows/events alone.

---

## 2. Classification

Legend: **Needed** = must work (at least guest-locally) for the first
window milestone. **Stub** = must exist and answer safely; real
semantics deferred. **Defer** = not needed; may be absent behind the
stub, must fail loudly/logged if exercised, never silently misbehave.

| # | Capability | Class | First-window behaviour |
|---|---|---|---|
| P1 | `NSPasteboard.general` singleton exists; repeated access returns the same proxy | **Needed** | Broker/stub returns one stable proxy object per guest process. AppKit's text system and menu validation ask for it unprompted. |
| P2 | `changeCount` is monotonic; bumps on every clear/write | **Needed** | Guest-local counter. A constant `0` is a bug: apps enable Paste by polling `changeCount` increases and would never enable it. |
| P3 | `clearContents`, `declareTypes:owner:` | **Needed** | Guest-local: clear the in-memory type→`Data` store, bump `changeCount`, remember owner, fire `pasteboardChanged:` on later changes. |
| P4 | Plain-text round-trip: `setString:forType:` / `stringForType:` with `public.utf8-plain-text` (`NSPasteboardTypeString`) | **Needed iff editable text; otherwise Stub-with-store** | Implement the guest-local store anyway — it is ~30 lines and makes ⌘C/⌘X/⌘V inside the guest work for free via `NSText`'s `writeSelectionToPasteboard:` / `readSelectionFromPasteboard:`. Defer only the *host-visible* half (P9). |
| P5 | Opaque-type store: `setData:forType:` / `dataForType:`, `types` / `availableTypes` | **Needed (as store)** | Store bytes verbatim per UTI string. No decoding, no UTI-conformance expansion in v1 — a guest that writes `public.png` and reads it back in-process works; a guest that expects `public.html`→text conformance does not, and logs it. |
| P6 | `NSPasteboardItem` creation and `writeObjects:` / `readObjectsForClasses:options:` for already-supported classes (`NSString`, `NSURL` file URLs already in store) | **Stub** | Construct item proxies from store contents; `writeObjects:` materialises items into the guest-local store. Object decoding for `NSImage`/`NSColor`/custom `NSPasteboardReading` classes: return what is trivially convertible, else empty array + log. |
| P7 | Owner callbacks and lazy providers: `NSPasteboardOwner.pasteboardChanged:`, `NSPasteboardItemDataProvider`, `NSPasteboardWriting.pasteboardPropertyListForType:` | **Stub** | `declareTypes:owner:` records the owner; `pasteboardChanged:` is delivered guest-side when the store changes. Lazy *provision* (`provideDataForType:` on read) is **Defer**: it requires calling back into guest code mid-read — re-entrancy the interpreter/broker protocol does not have yet. Log + return `nil` data. |
| P8 | Named pasteboards (`pasteboardWithName:`, `pasteboardWithUniqueName:`, `removePasteboardWithName:`), incl. the find pasteboard | **Stub** | Guest-local named registry mapping name→store, same semantics as P2–P5. No persistence, no cross-process visibility. Find pasteboard is just a name; nothing special needed. |
| P9 | Talking to the **host** general pasteboard: guest ⌘C visible to native apps, native ⌘C readable by guest | **Defer** | Never touch host `pboard` under the translator's identity in the minimal app (identity/privacy, §5). If guest code reads the general pasteboard, it reads the *guest-local* store and logs once: "host pasteboard not bridged". |
| P10 | Rich types: RTF/RTFD/HTML interpretation, image/PDF/color/sound types, custom UTIs, `readObjectsForClasses:` with `NSPasteboardReadingOptions` (e.g. file-URLs-only) | **Defer** | Opaque bytes only (P5). No HTML→text flattening, no `NSURL` promise resolution. Exception carved out at P6: file-URL items already materialised in the store. |
| P11 | Promised files / file promises (`NSFilePromiseWriting`, promised-file drag items) | **Defer** | A "promise" is a callback asking the source process to *produce a file later* — a cross-process rendezvous. Stub: item carries no promise; drop of a promised-file item yields no file and logs. |
| D1 | `registerForDraggedTypes:` / `unregisterDraggedTypes:` on views | **Needed (as no-op-with-record)** | Record the type list on the view proxy; callers (table views, text views, nib setup) must not trap. Nothing is ever delivered in v1. |
| D2 | Destination callbacks (`draggingEntered:`, `draggingUpdated:`, `draggingExited:`, `prepareForDragOperation:`, `performDragOperation:`, `concludeDragOperation:`) | **Stub** | Methods must be *dispatchable* if AppKit probes `respondsToSelector:` — answer by real guest class membership (they are guest classes; default `NSResponder` answers fail). Never invoked by the broker in v1. |
| D3 | Internal drag: guest view drags onto another guest view (`beginDraggingSessionWithItems:event:source:`, `dragImage:fromRect:offset:event:pasteboard:source:slideBack:`) | **Defer** | The cheap-looking case is not cheap: even intra-app sessions are broker/WindowServer-mediated in the proxy architecture. Stub `beginDraggingSession…` returns a session proxy that is immediately ended (`draggingSession:endedAtPoint:operation:` with `NSDragOperationNone` if the source implements it) and logs. Do not hang waiting for a drop that cannot arrive. |
| D4 | External drag-in (Finder/other apps → guest window) and drag-out (guest → Finder/other apps) | **Defer** | Requires the broker to translate a live WindowServer drag session into guest `NSDraggingInfo` + a *materialised* dragging pasteboard, and vice versa. Gate: after keyboard/mouse/resize are solid. |
| D5 | Drag image rendering, spring-loaded windows, drag-session suspend/resume, multi-space drags | **Defer** | All consequences of D4; no partial credit available in v1. |
| D6 | The dragging pasteboard itself (`draggingPasteboard`, valid only during a session) | **Defer** (with P8 stub) | If reached, hand out a fresh guest-local named pasteboard, empty, and log. Never hand out the general-pasteboard proxy: lifetime and contents differ, and guests legitimately cache the dragging one across the session only. |
| S1 | `NSApp.servicesMenu` exists; `setServicesMenu:`; `[NSApplication registerServicesMenuSendTypes:returnTypes:]` | **Needed (as no-op-with-record)** | AppKit builds a default main menu containing a Services item; guest setup commonly calls `registerServicesMenuSendTypes:returnTypes:` at launch. Record the types, menu item present but always disabled/empty. Must not trap, must not contact `launchd`. |
| S2 | Guest *consumes* system Services (Edit ▸ Services populated by other apps) | **Defer** | Population is LaunchServices' job over signed peers; the guest has no valid service-provider registry entry under its own identity. Empty submenu is the honest v1 answer. |
| S3 | Guest *provides* a Service (`Info.plist` `NSServices`, `NSRegisterServicesProvider`, provider selectors such as `…Selection:userData:error:` receiving/returning a pasteboard) | **Defer** | Full Apple-Events-to-guest-selector dispatch plus pasteboard return plumbing. Out until P9 (host pasteboard bridge) exists — return data travels on it. |
| S4 | `NSSharingService` / share sheet (`availableSharingServicesForItems:`, `performWithItems:`) | **Stub → Defer semantics** | `availableSharingServicesForItems:` returns `@[]`; a named-service proxy may exist so `respondsToSelector:` passes, but `performWithItems:` logs and no-ops. Share UI is a host XPC service (see `NSSharingService` picker extensions) — same wall as S2. |
| S5 | Shelling out to `pbcopy`/`pbpaste` from guest code | **Defer / not supported** | Would silently bridge to the host pasteboard under the translator's identity (§5). Guest-local store only; document, don't emulate. |

Boundary note: dropping a file on the app *icon*, `CFBundleDocumentTypes`,
and `kAEOpenDocuments` are LaunchServices/Apple-Events territory
(other agents-app docs), not this one — but they share the P10/P11
file-URL and promised-file deferral above.

---

## 3. The minimal stub contract

Pin these return values; "plausible but wrong" is worse than "empty but
honest" (17-frameworks-gui §7):

| API | First-window answer |
|---|---|
| `+[NSPasteboard generalPasteboard]` | Stable guest-local proxy (P1) |
| `-changeCount` | Monotonic guest-local counter, starts ≥1, +1 per mutation (P2) |
| `-clearContents` / `-declareTypes:owner:` | Mutate guest-local store, return new `changeCount` (P3) |
| `-stringForType:` (`.string`) | Stored string or `nil` |
| `-dataForType:` / `-availableTypes` / `-types` | Stored bytes / stored UTI list, `@[]`/`nil` when empty |
| `-setString:forType:`, `-setData:forType:`, `-setPropertyList:forType:` | Store; return `YES` (property lists serialised guest-side; reading them back works in-process) |
| `-readObjectsForClasses:options:` | Convert stored items only for classes in P6; else `@[]` + one-time log |
| `-writeObjects:` | Materialise `NSPasteboardWriting` objects into store via `pasteboardPropertyListForType:`; `YES` on in-process success |
| `[NSPasteboard pasteboardWithName:]` etc. | Guest-local named store (P8); unique-name variant mints a UUID name |
| `-[NSView registerForDraggedTypes:]` | Record, return `void` (D1) |
| `-[NSView beginDraggingSessionWithItems:event:source:]` | Session proxy, immediately ended with `NSDragOperationNone`, logged (D3) |
| `-[NSApplication registerServicesMenuSendTypes:returnTypes:]` | Record types, no-op (S1) |
| `+[NSSharingService availableSharingServicesForItems:]` | `@[]` (S4) |
| Anything reaching host `pboard`/WindowServer drag/`'usrv'` | One-time log line naming the API + "deferred past first window"; return the empty/nil/`NO` form above. Never a trap, never a hang. |

Two traps to avoid explicitly:

1. **Polling loops.** Apps commonly poll `generalPasteboard.changeCount`
   on a timer/run-loop source to enable Paste. P2's counter makes this
   terminate correctly; a stub returning the store's *contents* check
   instead would spin or deadlock against the interpreter loop.
2. **Mid-read callbacks.** Lazy providers (P7) and promised files (P11)
   both require host→guest re-entrant calls during a read that the
   broker may be servicing synchronously. Deferral is not laziness;
   v1 has no safe re-entrancy contract for it yet.

---

## 4. Unlock sequence after the first window

In order; each step gates on the previous one's fixtures passing:

1. **Guest-local pasteboard completeness** (P6–P8 done properly):
   `NSPasteboardWriting`/`Reading` round-trips for `NSString`, `NSURL`,
   `NSImage` (as opaque TIFF/PNG data), `NSColor`; owner `pasteboardChanged:`
   delivery verified against a real guest text view's ⌘C/⌘V.
2. **Host pasteboard bridge, plain text only** (P9): broker mediates
   `pboard` for `public.utf8-plain-text` (and later file URLs). This is
   an explicit identity decision (§5), not a bug fix — ship it behind
   the same user-facing honesty as brokered windows.
3. **Internal drag** (D3): only if the events architecture proves
   sessions can be brokered cheaply for same-process drags.
4. **External drag + promised files** (D4, P11): session translation,
   materialisation of dragging-pasteboard items at drop time.
5. **Services provide/consume + Sharing** (S2–S4): Apple-Events dispatch
   to guest provider selectors; requires step 2's pasteboard.
6. **Rich types** (P10): RTF/HTML flattening belongs with the text
   system work; image types with the drawing work. Neither gates the
   above.

---

## 5. Risks and open questions

- **Identity (load-bearing).** Writing to the host general pasteboard
  publishes guest content to every app under the *translator's*
  identity; reading it imports data the guest app never asked its
  entitlements for. Agent 17 §5's rule applies verbatim: the broker
  acts visibly as the translator/broker — no guest-identity
  impersonation toward host services. This is why P9 is a gated
  decision, not part of "make paste work".
- **Privacy leakage in the guest-local store.** Even guest-only
  pasteboard contents must not outlive the guest process or be written
  to disk/logs. In-memory only, cleared on process exit.
- **UTI conformance creep.** "Just add HTML→text" (P10) pulls in
  conformance-graph queries (`UTTypeConformsTo`) over guest strings.
  Keep the v1 store keyed by exact UTI; revisit with the text-system
  agent.
- **Dragging-pasteboard lifetime.** Guests may retain
  `draggingPasteboard` past drop; AppKit semantics say contents are
  then invalid. The D6 stub (fresh empty pasteboard) makes such misuse
  fail benignly instead of reading the general pasteboard.
- **Open:** does the chosen minimal guest app contain an editable
  `NSTextField`/`NSTextView`? If yes, P4 is Needed and its fixture
  (copy in guest, quit, paste in guest after relaunch must *fail* —
  store is in-memory) belongs in the first-window test set. If the
  window is display-only, P4's store still ships but is untested by
  the milestone.
- **Open:** if the broker architecture is rejected in favour of
  guest-runtime AppKit emulation, D3 (internal drag) gets cheaper and
  D4 does not get cheaper at all — reclassify D3 only, keep the rest.

---

## 6. First-window acceptance fixtures

1. Guest launches; view setup calls `registerForDraggedTypes:`,
   `[NSApplication registerServicesMenuSendTypes:…]`, and reads
   `generalPasteboard.changeCount` — no trap, no log spam beyond the
   single deferred-API line where applicable.
2. Default main menu (with empty Services item) validates without
   error; Edit ▸ Paste is disabled when the guest-local store is empty
   and enabled after a guest-internal copy (only if editable text is
   in scope, §5).
3. `changeCount` strictly increases across `clearContents` +
   `declareTypes:owner:` + `setString:forType:`; `pasteboardChanged:`
   reaches the registered owner guest-side.
4. Pasteboard round-trip in-process: write `NSString` + opaque
   `public.png` bytes, read back identical; `availableTypes` exact.
5. Negative: guest calls `beginDraggingSessionWithItems:…` → process
   stays alive, session ends with `NSDragOperationNone`, one log line;
   guest reads host-copied text → gets guest-local (empty) result, not
   stale host data, one log line.
6. Quit/relaunch: pasteboard store empty (no persistence), `changeCount`
   reset — proving nothing leaked to host `pboard` or disk.
