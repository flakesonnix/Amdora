# 17 (agents-app) — NSWindow `alloc`/`initWithContentRect:…` via host `objc_msgSend`

Status: **design spec, not yet implemented** in `src/tl.c` (today only
`libSystem` is resolved; see §6). This document covers exactly one crossing:
the guest's arm64

```objc
NSWindow *w = [[NSWindow alloc] initWithContentRect:NSMakeRect(100, 100, 320, 200)
                                         styleMask:NSTitled | NSClosable
                                           backing:NSBackingStoreBuffered
                                             defer:YES];
```

reaching a native x86_64 host `objc_msgSend` in `libobjc`/`AppKit`, and what
must be true about the object it produces — allocation and identity (§2),
argument marshaling for the initializer (§3), backing store (§4), deferred
creation (§5), and window ordering (§5–§6). Delegate/callback IMPs, guest
subclasses of `NSWindow`, and the run loop itself are companion topics
(`08-imp-trampoline.md`, `19-eventloop.md`/`45-runloop-timers.md`); they are
referenced only where window creation/ordering depends on them.

Direction, as in the rest of `agents-app/` (and opposite to the premise of
`agents/17-frameworks-gui.md`): **host = Intel x86_64** (Tl interpreter +
native x86_64 AppKit), **guest = arm64 interpreted**. That inversion is what
makes this document's answer short: host AppKit can run *in-process*, the
window object is a real host object, and no object proxy is needed. The work
is marshaling, not object bridging.

Grounding: SDK headers (`NSWindow.h:293`, `NSGraphics.h:95–99`,
`NSGeometry.h`), cross-compiled/`llvm-objdump` inspection of both ABIs for
this exact call (§3), host `NSWindow` method type encodings queried from the
x86_64 runtime, and a native x86_64 test program on macOS 15.8.5 observing
`defer:`/`windowNumber`/`isVisible` transitions (§5). Where a claim was
host-observed it is marked as such.

---

## 1. The call sequence, end to end

| # | Guest operation | Guest-side form | What the loader/interpreter must supply |
|---|---|---|---|
| 1 | Class reference `_OBJC_CLASS_$_NSWindow` (`__objc_classrefs`, `__DATA`) | data import, a pointer to a `Class` struct | **Host** `Class` pointer for `NSWindow` (x86_64 `libobjc` class object in the shared cache). Bound at load like any data import; must not be 0 or a guest fake (§2.3). |
| 2 | Selector `alloc`, `initWithContentRect:styleMask:backing:defer:` | `__objc_selrefs` entries pointing at guest `__objc_methname` strings | Host-canonical `SEL`s (host `sel_getUid`/`sel_registerName` results) — the loader pass specified in `11-selectors.md`. The guest's `x1` at each `objc_msgSend` is already a host `SEL` pointer; no per-call string work. |
| 3 | `objc_msgSend(NSWindowClass, @selector(alloc))` | imported `_objc_msgSend` stub → `tl` host dispatch | Host x86_64 `objc_msgSend` (`dlsym` on `libobjc.A.dylib`, loaded via AppKit). Receiver+selector only; trivially marshalable (§3.1). |
| 4 | `objc_msgSend(w, @selector(initWithContentRect:styleMask:backing:defer:), rect, style, backing, defer)` | imported `_objc_msgSend` stub | Signature-aware frame rebuild: `NSRect` moves from guest FP registers to the host stack (§3.2). Method type encoding (host-observed): `@68@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16Q48Q56c64` (`Q`=style/backing, `c`=`BOOL` defer on x86_64; arm64 guest metadata says `B64` — same 1-byte slot, different signedness letter). Return `@` = `id`. |
| 5 | Later: `orderFront:`, `makeKeyAndOrderFront:`, `orderOut:`, `windowNumber`, `isVisible`, … | same stub | Scalar receivers/args mostly forward cleanly; struct-returning selectors (`frame`, `contentRectForFrameRect:`) need the §3.3 return path. |

Prerequisite at load (not at first window): `tl` must actually load the
x86_64 frameworks — `dlopen` (or link) `AppKit`/`Foundation`/`libobjc` with
`RTLD_GLOBAL` may be needed before `objc_getClass("NSWindow")` succeeds, and
data imports `_OBJC_CLASS_$_NSWindow` (and siblings like
`_OBJC_CLASS_$_NSApplication`, `NSNotificationCenter`, …) must bind to real
host class pointers. Current `resolve_symbol()` only opens
`/usr/lib/libSystem.B.dylib` then `RTLD_DEFAULT`, and silently substitutes a
return-0 stub for anything unresolved (`src/tl.c:104–120`) — for a class
reference that would write `0` into `__objc_classrefs` and turn step 3 into a
message to `nil`, i.e. a silently-nil window. Class/framework imports need
loud load failure, not the stub (contrast the weak-import case).

---

## 2. Object allocation and identity — host `malloc`-backed, passed through verbatim

### 2.1 What `+alloc` does on the host

`objc_msgSend([NSWindow class], @selector(alloc))` dispatches on the host
metaclass to `NSObject +alloc` → `class_createInstance`, which (host libobjc)
`calloc`s `class_getInstanceSize(NSWindow)` bytes — host-observed **456 bytes**
on x86_64 macOS 15.8.5 — zeroes them, stamps `isa` = host `NSWindow` class,
and initializes the reference count. The result is an ordinary host-heap
pointer (nanovm/malloc zone, e.g. `0x600001f68050`-shaped), indistinguishable
in kind from a host `malloc()` result the guest already receives today
(`src/tl.c:71–72` explicitly anticipates host-heap pointers in guest hands).

### 2.2 Where the object lives relative to "guest memory"

**Not in guest memory.** Guest segments and guest stacks are the slid
mappings registered in `g_regions` (`src/tl.c:57–70`, `add_region` at segment
map and stack setup); the `NSWindow` instance is host heap, interleaved with
— indeed allocated by the same host allocator as — guest `malloc` results,
since guest `malloc` is itself forwarded to host `malloc`. There is no
separate "guest heap" to place it in, and placing it there would be wrong
(§2.4).

What the guest holds is the **bit-identical host pointer value**: the
interpreter copies host `rax` → guest `x0` (`src/tl.c:611–613`), and guest
code then stores that value in its own stack slots, globals, and ivars
exactly as native arm64 guest code would store an arm64 `id`. Identity is
therefore preserved by construction:

- Pointer equality (`w == w2`, `isEqual:` fast paths, `NSArray containsObject:`)
  compares two host pointers the guest saw verbatim — consistent.
- `object_getClass(w)`, `isKindOfClass:`, `respondsToSelector:` run host-side
  against host `isa` — correct single-runtime answers.
- Retain/release: guest ARC inserts host `objc_retain`/`objc_release`/
  `objc_autorelease` calls on that pointer (`42-arc.md`); the single host
  refcount/side-table entry is the only count. No shadow count to desync.
- `SEL` and `Class` values the guest manipulates are likewise host pointers
  (§1 rows 1–2); a window handed back to the guest by a host callback (e.g.
  `notification.object`) arrives as the same host pointer it already holds.

The rule for implementers: **`id`, `Class`, and `SEL` values cross the
boundary untranslated, always.** The interpreter must never range-check them
against `g_regions`, "fix" them, or substitute a guest-side stand-in. (This
is safe precisely because guest and host share one address space and the
interpreter dereferences guest addresses as host VAs — `rd_mem`/`wr_mem`
already `memcpy` at arbitrary host VAs, with `CHECK_MEM` being warn-only.)

### 2.3 Hazards of pass-through (bounded, all manageable)

1. **Guest dereferences the object directly.** Guest code that loads `w->isa`
   or a subclass ivar at a compile-time offset performs a real load at a host
   heap address. For `isa` this works (host word, host class). For guest
   *subclass* ivars it works only if host and guest ivar layout agree —
   true for same-shaped declarations under LP64 (both 8-byte pointers/
   `CGFloat`s), not guaranteed for exotic ivars (vectors, `long double`,
   unions). And a guest-defined subclass is only usable at all once its class
   is registered with the *host* runtime with trampolined IMPs
   (`08-imp-trampoline.md`); a purely guest-registered subclass cannot be
   `alloc`'d host-side. Plain `NSWindow` (no guest subclass) has no
   guest-visible ivars beyond `isa`, so this hazard does not arise for this
   document's scope.
2. **Tagged pointers.** Host small objects (`NSNumber` booleans, short
   strings) reach the guest as tagged values with high bits set. Pass-through
   preserves them; the danger is only interpreter code that validates data
   pointers (e.g. `strip_pac`/region checks applied to *data* rather than to
   `pc`). Keep such checks off the `id` path.
3. **Lifetime is the guest's own ObjC semantics.** Host frees the storage at
   refcount 0 (`object_dispose` → host `free`); a guest holding a dangling
   copy behaves exactly as native dangling-`id` code behaves. The translator
   adds no use-after-free protection — same as native, acceptable.
4. **Printing/comparing against golden native-arm64 output** will differ
   (host heap addresses, host class addresses). Diagnostics only; no
   functional impact. `TL_TRACE_IMPORTS` logs already print host pointers.
5. **Guest must never `free()`/`realloc()` an `id`** — true natively, and
   here doubly true because guest `free` *is* host `free` on the same arena,
   so a stray `free(w)` would really free the object under host libobjc.

### 2.4 Why not a proxy object in guest memory?

A guest-memory proxy (fake `isa`, side table mapping proxy ↔ host window)
is the design `agents/17-frameworks-gui.md` §6.3 sketches for a
*b*roker-process* architecture, where host objects live in another process
and raw pointers cannot cross. Here they can and do: one process, one VA
space, host `objc_msgSend` called natively. A proxy would *add* failure
modes — broken `==` across the boundary, double refcounts, weak-table
mismatch (`43-weak-refs.md`), guest `isa` reads returning a fake class that
host code then messages — to solve a problem this architecture doesn't have.
Reserve proxies for the broker design; pass through here.

---

## 3. Marshaling `alloc` and the designated initializer

### 3.1 `alloc` — no work beyond §1

`+alloc` takes only receiver+selector and returns `id`. Guest `x0`=class,
`x1`=`alloc` SEL; host `rdi`/`rsi` the same; host `rax`→guest `x0`.
Generic forwarding is already correct for this selector.

### 3.2 `initWithContentRect:styleMask:backing:defer:` — the rect must move

Host-observed encodings (above): args after `self`/`_cmd` are
`{CGRect={CGPoint=dd}{CGSize=dd}}` (32 bytes, four `double`s),
`Q` (styleMask), `Q` (backing — `NSBackingStoreType` is integral),
`c`/`B` (defer `BOOL`, 1 byte). The two ABIs place them differently
(verified by cross-compiling this exact call and disassembling):

| Argument | arm64 guest (AAPCS64/Darwin) | x86_64 host (SysV) |
|---|---|---|
| `self` | `x0` | `rdi` |
| `sel` | `x1` | `rsi` |
| `contentRect` (32 B) | `d0`–`d3` (HFA: 4 homogeneous doubles in FP regs) | **stack**: 32-byte copy at `[rsp]` (MEMORY class — >16-byte struct) |
| `styleMask` | `x2` | `rdx` |
| `backing` | `x3` | `rcx` |
| `defer` | `w4` (low byte) | `r8b` (low byte) |
| return | `x0` (`id`) | `rax` |

Two consequences worth stating plainly:

- **The scalar args accidentally align.** Because the MEMORY-class rect
  consumes no GP register on SysV, guest `x2/x3/x4` land exactly in host
  `rdx/rcx/r8`. Blunt GP forwarding gets style/backing/defer right — do not
  "fix" an alignment that isn't broken.
- **The rect is silently lost by today's dispatcher.** `host_call_dispatch`
  (`src/tl.c:594–611`) forwards `x0–x5` plus 8 stack words from guest
  `[sp]`, with FP handling only for a hard-coded math/`printf` list;
  `objc_msgSend` is in neither table, and `tl_host_call` zeroes `rax` but
  sets no `xmm` registers. Host AppKit would read the `NSRect` from the host
  stack slot — which the gate filled with *guest stack garbage* — producing
  a garbage origin/size: a window clamped/rejected by WindowServer, a
  nonsense frame, or a backing-store allocation of absurd size (§4).
  This is the single blocking bug for window creation.

The fix is a **signature-aware `objc_msgSend` interceptor**, not another
entry in a name table (selectors are dynamic — the name isn't even available
without projecting the `SEL`):

1. On entry to any `objc_msgSend`/`objc_msgSendSuper2`/`objc_msgSend_stret`/
   `objc_msgSend_fpret` stub, read receiver (`x0`) and selector (`x1`; for
   `Super2`, the `objc_super` pair) — both already host values (§2).
2. Look up the method's type encoding in the **host** runtime
   (`class_getInstanceMethod`/metaclass walk + `method_getTypeEncoding`, or
   the IMP's own encoding). Parse types only — encoding *offsets* are
   logical slot numbers, identical across the ABIs here, but physical
   placement must be recomputed per target ABI. Unknown selector on a host
   class (e.g. a guest category method the host runtime doesn't have):
   fail loud naming class+selector, per `agents/17` §7's no-silent-stub rule.
3. Classify each argument under both ABIs (GP vs FP/HFA vs MEMORY/stack,
   sizes from the encoding) and rebuild the host frame: GP → `rdi,rsi,rdx,
   rcx,r8,r9`; FP/HFA → `xmm0–7` with `al` = vector-register count (the
   existing `tl_host_call_fp` gate loads `xmm0–7` and sets `rax=nfp`, but
   captures only `xmm0` on return — extend it, §3.3); MEMORY structs →
   stack slots in order, scalars continuing in GP registers after them.
   For this initializer that is: `rdi=self, rsi=sel, rdx=style, rcx=backing,
   r8b=defer`, and the four doubles from guest `v0–v3` written as a 32-byte
   stack copy. (`NSPoint`-sized 16-byte args on other selectors invert the
   pattern — SysV puts them in `xmm0/xmm1`, arm64 in `d0/d1` — which is why
   the classification must be generic, driven by the encoding, with this
   initializer as the fast-path test case, not a hard-coded special case
   that rots.)
4. Call host `objc_msgSend` (or the `_stret` variant when the return type
   needs a hidden pointer, §3.3) through the extended gate; write the
   result back per §3.3; resume at guest `x30` as today.

Guest variadic use of `objc_msgSend` itself (the `...` in its prototype) is
never actually variadic at the machine level: the compiler has already
placed the method's arguments per the *method's* signature before the call
(the disassembly in §3's grounding shows exactly that). The interceptor
above is therefore signature-directed dispatch, matching how the guest
compiler already behaved.

### 3.3 Returns: `id` is free; `NSRect` returns need the stret path

- `init…`/`alloc` return `id` in `rax`→`x0`: nothing to do (masking aside).
- `BOOL`-returning selectors (`isVisible`, `isKeyWindow`, …): host writes
  only `al`; guest code expects a zero-extended `w0`. Mask `x0 &= 0xFF`
  (today's dispatcher writes full `rax` back — the gate zeroes `rax` before
  variadic calls but a callee may leave high bytes; masking is cheap
  insurance, and the interceptor knows the return type).
- `NSRect`-returning selectors (`frame`, `contentRectForFrameRect:`,
  `frameRectForContentRect:`): arm64 returns the HFA in `d0–d3`; x86_64
  classifies `NSRect` MEMORY and returns it via a hidden first argument
  (guest's `objc_msgSend` call sites for these use the plain entry on arm64;
  host requires `objc_msgSend_stret` with `rdi=self, rsi=sel, rdx=sretbuf`).
  Translator: allocate a 32-byte host temp, call stret, copy the four
  doubles into guest `cpu.v[0..3]` low words, discard temp. The existing
  FP gate's single-`xmm0` capture (`src/host_call.s:96–99`) is insufficient;
  the extended gate needs a full return-capture mode keyed by the encoding.

### 3.4 Exceptions crossing the init call

A throwing initializer (`initWithCoder:` explicitly "will throw";
invalid `styleMask` combinations assert/throw) raises a host `NSException`
that unwinds through `tl_host_call`'s assembly frame, which has no unwind
personality for it: the process aborts rather than delivering a catchable
exception to guest `@try/@catch`. Acceptable for v1 (loud crash, named
selector in the trace), but record it here so it isn't mistaken for a
marshaling bug when it surfaces. Bridging host exceptions into the guest
exception machinery is the `agents/10-exceptions.md` problem, not this one.

---

## 4. Backing store

The `backing:` argument takes `NSBackingStoreBuffered` (**2**, the only
live value); `NSBackingStoreRetained` (0) and `NSBackingStoreNonretained`
(1) have been synonyms of Buffered since OS X 10.12 (`NSGraphics.h:95–99`).
The argument forwards as a plain integer (§3.2); modern AppKit/WindowServer
decide actual storage. What "backing store" is on current macOS, and why the
translator never touches a pixel:

- At server-window creation (§5), SkyLight/`CGS` creates the WindowServer
  window and its backing store: an IOSurface/compositor-backed surface,
  sized to the **frame rect × `backingScaleFactor`** of the screen the
  window lands on (Retina 2× doubles the pixels; `backingAlignedRect:`/
  `convertRectToBacking:` exist precisely so apps don't compute this).
  Depth/color-space come from the screen and `defaultDepthLimit`.
- Drawing (`NSView drawRect:`, layer-backed content) commits through
  AppKit's display cycle / CA transaction to that surface; WindowServer
  composites it with other windows. Pixels live in WindowServer/GPU memory,
  never in a guest- or host-addressable buffer the translator must mirror.
- The surface is **resized server-side** when the window moves across
  displays of different scale/color-space
  (`NSWindowDidChangeBackingPropertiesNotification`). The translator must
  not cache a rect→pixels conversion at init time — pass the content rect
  once, let host AppKit own all subsequent geometry. (It already does:
  host-observed, a 200-pt-high content rect with titled style yields a
  228-pt frame — title-bar arithmetic is host-side.)
- Failure coupling: the only backing-store failure the translator can
  *cause* is via §3.2's garbage rect (absurd width/height → absurd surface
  request → AppKit exception/failure deep inside WindowServer client code,
  far from the marshaling bug). Getting the rect onto the host stack
  correctly is what makes §4 a non-issue.

`backingType`/`depthLimit`/`hasShadow` queries after init are ordinary host
messages (§3.3 scalar returns); a guest `CGContext` obtained via
`window.graphicsContext`/`lockFocus` is a host object obeying §2's
pass-through rule likewise.

---

## 5. Deferred creation (`defer:`) and ordering — host semantics, observed

`defer` controls *when the WindowServer window and its backing store are
created*, not when the `NSWindow` object becomes usable. Both values produce
a fully initialized, messageable host object immediately (content view,
delegate, title, frame math all live host-side from init). Host-observed on
macOS 15.8.5 (native x86_64 test, `[NSApplication sharedApplication]` first):

| | `defer:NO` | `defer:YES` |
|---|---|---|
| After `init…`: `windowNumber` | assigned (e.g. 1268) | **−1** |
| After `init…`: `isVisible` | `NO` | `NO` |
| After first `orderFront:` | unchanged number, `isVisible=YES` | number assigned (e.g. 1269), `isVisible=YES` |
| After `orderOut:` | number retained, `isVisible=NO` | number retained, `isVisible=NO` |

Rules that follow:

- **`defer:YES`** postpones the CGS window + backing store until the window
  is first ordered front (`orderFront:`, `orderFrontRegardless`,
  `makeKeyAndOrderFront:`, …). Before that: `windowNumber == -1`, invisible
  to `+[NSWindow windowNumberAtPoint:…]`/screen queries, zero server cost —
  the standard pattern for windows created speculatively at launch.
  Ordering out, or closing/dealloc'ing, a never-created deferred window
  never creates a server window.
- **`defer:NO`** creates the CGS window and backing store at init (number
  assigned immediately) but still orders it **out**: invisibility until an
  ordering call is unaffected by `defer`.
- Once created (either way), ordering changes visibility/z-order only;
  `windowNumber` is stable for the window's life, and `orderOut:`/`close`
  keep the number and backing store.

**Translator implications:** with pass-through host objects there is nothing
to implement — do not second-guess creation timing. In particular, do not
force-create deferred windows (accelerator "helpfully" ordering them front
or querying `windowNumber` expecting a value) — timing is guest-observable
state (`windowNumber == -1` branches exist in real code). This is a concrete
dividend of §2.4: had windows been proxied/stubbed, `defer:` would need its
own emulated state machine (uncreated → created-on-order → ordered-out),
which is exactly the class of hollow-stub semantics `agents/17` §7 warns
against.

### Ordering mechanics the guest can reach

All of these are thin host messages whose scalar arguments forward per §3
and whose effects are executed by AppKit/SkyLight in-process:

- `orderFront:` / `orderFrontRegardless` (differs in key-window/app-activation
  side effects, host decides), `makeKeyAndOrderFront:`, `orderBack:`,
  `orderOut:`, `orderWindow:relativeTo:` (argument is a *window number* —
  a small integer the WindowServer assigned, §2 pass-through applies to the
  `NSInteger` value, returned untouched), `setLevel:` (window level →
  CGS ordering level), `setCollectionBehavior:` (spaces/full-screen).
- Queries: `windowNumber` (§5 table incl. −1 sentinel), `isVisible`,
  `isKeyWindow`/`isMainWindow`, `+windowNumbersWithOptions:` (returns host
  `NSArray<NSNumber*>` — both objects are §2 pass-through citizens; the
  numbers inside are WS ids), `+windowNumberAtPoint:belowWindowWithWindowNumber:`
  (may return *another app's* window number — a plain integer, no
  translation; the guest cannot do more with it than pass it back to APIs
  that accept numbers).
- Sheets/panels/miniaturization: parent-relative ordering is AppKit/
  WindowServer state, host-owned; the guest messages look identical.

Two conditions for ordering to *mean* anything beyond `isVisible=YES`:

1. **An `NSApplication` exists.** Host-observed: creating the first window
   lazily creates the shared `NSApplication` even if the guest never calls
   `+[NSApplication sharedApplication]`; creation and `orderFront:` then
   succeed with no explicit app setup. But a CLI-launched, unsigned `tl`
   binary gets the default **prohibited** activation policy (no Dock icon,
   cannot become active): windows order and display, but are not key/main
   and receive no keyboard focus. Guest code calling
   `setActivationPolicy:NSApplicationActivationPolicyRegular` +
   activation messages forwards normally and fixes this host-side; the
   translator must not intercept those selectors.
2. **A display cycle runs.** Ordering is a synchronous CGS call — the
   server window appears even if the guest never spins a run loop
   (host-observed `isVisible=YES` with no `[NSApp run]`). But *drawing*
   flushes on AppKit's deferred display cycle, and mouse/key events only
   arrive via the host run loop. If the guest calls `[NSApp run]` or
   `CFRunLoopRun`, that blocks the guest thread inside the host call — fine
   (guest thread = host thread) — and the first event that targets a guest
   view/delegate then needs the host→guest IMP trampoline
   (`08-imp-trampoline.md`); today that path exits 126 ("pc not in guest
   memory / unsupported host callback", `src/tl.c:644–646`). A window that
   shows but dies on first click is the signature of that missing piece,
   not of anything in this document.

WindowServer attributes every window to the `tl` host process — its bundle
identity (none/ad-hoc), its TCC prompts, its Dock presence. Ordering across
spaces/levels against other apps' windows works because it's all one
WindowServer z-order per level+space; there is no per-guest namespace to
translate (window numbers are global WS ids, not pointers).

---

## 6. Gap analysis: current `src/tl.c` vs. this design

| Requirement | Today | Needed |
|---|---|---|
| Load x86_64 AppKit/Foundation/libobjc; resolve `_OBJC_CLASS_$_NSWindow`, `objc_msgSend` family, `objc_getClass`, `sel_getUid` | `resolve_symbol` tries libSystem then `RTLD_DEFAULT`, else return-0 stub (`tl.c:104–120`); `tl` links only `-ldl` (Makefile) | `dlopen` frameworks `RTLD_GLOBAL` at startup (or `-framework AppKit`); loud failure for unresolved class/framework imports |
| `NSRect` arg `v0–v3` → host stack (§3.2) | Dropped; host reads guest-stack garbage as rect | Encoding-driven `objc_msgSend` interceptor + extended gate |
| FP args generally (`NSPoint` in `xmm`), `al` vector count | FP only for hard-coded math/`printf` names (`tl.c:582–592`, `try_printf_fp`) | Classify from method encoding; set `al` |
| `NSRect` returns via sret → guest `v0–v3` | Gate captures `xmm0` only (`host_call.s:96–99`); no sret handling | Stret selection + 32-byte temp → `cpu.v[]` copy (§3.3) |
| `BOOL` return masking | Full `rax` written to `x0` | Mask per return type (§3.3) |
| Host exceptions from init/AppKit | Unwind through assembly gate → abort | Accept-and-log for now (§3.4) |
| `id`/`Class`/`SEL` pass-through | Already the de-facto behavior (values copied verbatim) | Keep; audit any future pointer validation to exclude the `id` path (§2.3.2) |
| Deferred/backing/ordering semantics | — (host-provided once reached) | Nothing, provided no force-create/pump interception (§5) |

## 7. Summary

Creating an `NSWindow` from interpreted arm64 guest code is, in this
architecture, a *marshaling* problem with a *free* object model:

1. **Allocation/identity (§2):** host `objc_msgSend` `alloc`s a real,
   host-malloc-backed `NSWindow`; the guest receives the host pointer
   verbatim and every identity-sensitive operation (equality, refcounts,
   `isKindOfClass:`, weak refs) is host-consistent because there is exactly
   one runtime and one address space. Pass `id`/`Class`/`SEL` through
   untranslated; never proxy.
2. **Marshaling (§3):** `alloc` forwards trivially. The initializer's
   scalars already align across the ABIs; the 32-byte `NSRect` must be
   rebuilt from guest `d0–d3` onto the host stack, and `NSRect`-returning
   selectors need the stret path back into guest `v0–v3`. Drive it from host
   method type encodings in a generic `objc_msgSend` interceptor.
3. **Backing store (§4):** a WindowServer/IOSurface surface owned entirely
   by host AppKit; the translator's only obligation is not feeding it a
   garbage rect.
4. **Deferred creation & ordering (§5):** pure host semantics — `defer:YES`
   leaves `windowNumber == -1` and creates no server window until first
   ordering; `defer:NO` assigns a number at init but stays invisible until
   ordered. Implement nothing; merely don't force-create, and let
   `NSApplication` activation/run-loop messages forward so key-window and
   event behavior are host-enforced.

Once §6's loader + interceptor rows land, `[[NSWindow alloc]
initWithContentRect:…]` followed by `orderFront:` should produce a real,
correctly-sized, correctly-ordered window owned by the `tl` process — with
the remaining GUI unknowns (events, delegates, subviews) belonging to their
own companion documents, not to window creation.
