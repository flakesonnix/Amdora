# 37 — Swift arm64 `.app`: Requirements and Feasibility vs. the ObjC Minimal App

**Agent 37/50 · `agents-app/` series.** Question: what would it take for `tl`
to run a Swift arm64 `.app` (`@main`/`AppDelegate`, Swift runtime, Swift
metadata), how does that compare with the ObjC minimal app (agent 36 rungs
2–4), and what breaks first?

**Verdict up front**

- **Today: no Swift binary runs at all — not even `print("hello")`.** Verified
  on this machine (2026-12-26, macOS 15.8.5 x86_64, Swift 6.1.2,
  `tl` working tree incl. sibling agents' `objc_msgSend` bridge): a Swift CLI
  hello exits **139** after four host Swift calls; a Swift AppKit
  `@main AppDelegate` aborts on `objc_opt_self(guest class)` (“Attempt to use
  unknown class”); a SwiftUI `@main App` exits **126** on the first protocol
  witness-table lookup. The equivalent host-only ObjC minimal app
  (`[NSApplication sharedApplication]` … `terminate:`) exits **0**.
- **Feasibility class: strictly harder than ObjC rung 4** (guest delegate
  class). A Swift AppKit app needs *every* unsolved ObjC piece (guest-class
  registration, host→guest IMP trampolines, AppKit/WindowServer brokering —
  agents 17 §3.2, 10) **plus** three Swift-only subsystems with no ObjC
  analogue: (1) a Swift-ABI trampoline (`x8` indirect results, `x21` error
  register, multi-register returns, existential containers), (2) a metadata
  instantiation engine over `__swift5_*` sections, and (3) synthesis of
  host-domain protocol witness tables whose entries call back into guest
  code. Estimate against rung 4: **multiple ×, not +1 rung**; SwiftUI is a
  separate no-go spike until (1)–(3) exist for AppKit.
- **What breaks first is not the window, not WindowServer, and not the
  bundle.** Bundle resolution already works for these fixtures (`.app` path
  and bare-exe path behave identically, §2). The first break is at
  *runtime-image registration*: the guest's Swift/ObjC classes and types are
  never registered with any runtime — host `libobjc` aborts on the guest
  class pointer, and host `libswiftCore` is fed guest metadata pointers it
  cannot interpret. Everything downstream is unreachable until that is fixed.

---

## 1. Evidence base (fixtures built and run for this doc)

All fixtures cross-compiled `-target arm64-apple-macosx13.0` with the host
`swiftc` 6.1.2 / Apple clang 17.0.0, assembled into ad-hoc-signed `.app`
bundles where stated, and run via the current `TranslationLayer/tl-run`
(`TL_MAX_STEPS=500000`, `TL_TRACE_IMPORTS=1`). The `tl` working tree is being
modified by sibling agents (the `try_msgsend` ObjC bridge in `src/tl.c:549ff`
was present for these runs); results are a snapshot, not a release claim.

| Fixture | Shape | Undef syms (Swift/ObjC) | `LC_LOAD` libs (libswift\*) | Sections of note | Result under `tl` |
|---|---|---|---|---|---|
| `swhello` | top-level `print("swift hello \(40+2)")` | 14 (2/0) | 2 (1) | `__swift5_entry` | **exit 139**, no output. Dies after host calls `_allocateUninitializedArray`, `DefaultStringInterpolation.literalCapacity…`, `String._builtinStringLiteral…`, `appendLiteral…` (§5.1) |
| `swmain` | `@main struct … static func main()` + Foundation | 30 (17/0) | 9 (7) | `__swift5_entry/_types/_typeref/_fieldmd` | **exit 139**, same first calls as `swhello` |
| `swdelegate` | `@main final class AppDelegate: NSObject, NSApplicationDelegate`, manual `NSApplication.shared`/`delegate`/`run()` | 46 (25/11) | 18 (14) | all `__objc_*` + `__swift5_*` | **SIGABRT**: `objc_opt_self(0x10ae44660)` → `objc[pid]: Attempt to use unknown class 0x10ae446b0` (§5.2) |
| `swui` | SwiftUI `@main struct MyApp: App { WindowGroup { Text } }` | 61 (56/0) | 19 (16) | `__swift5_proto/_reflstr/_assocty` + above | **exit 126**: first `_swift_getWitnessTable(guest conformance, guest protocol)` returns, then `unsupported instruction … (x0=<host class>)` (§5.3) |
| `objcmini` | ObjC, host classes only: `sharedApplication`, `setActivationPolicy:`, `NSLog`, `terminate:` | 6 (0/4) | 5 (0) | `__objc_classrefs/_selrefs/_stubs` only | **exit 0**, log line printed — the comparator that passes |
| `objcapp` | ObjC + one guest class `D : NSObject`, `[D new]` | 8 (0/6) | 4 (0) | `__objc_classlist/_data/_const` | **SIGABRT**: `objc_opt_new(guest class)` → `Attempt to use unknown class` |
| `objcappkit` | ObjC `NSApplicationMain(0,0)` + guest delegate | 6 (0/3) | 5 (0) | as `objcapp` + methlists | hangs inside host `NSApplicationMain` (killed at timeout) |

Bundle form changes nothing: `tl-run SwDel.app`, `ObjCMini.app`, `SwCLI.app`
all resolve `Contents/MacOS/<CFBundleExecutable>` and then fail/pass exactly
as the bare executable. **The `.app` wrapper is solved for these fixtures;
the runtime is the entire problem** (consistent with agents 17 §3.3, 36 §1).

---

## 2. What a Swift arm64 `.app` actually is (vs. the ObjC one)

The bundle, `LC_MAIN`, and entry register contract are **identical** to an
ObjC app (agent 04: `LC_MAIN.entryoff` → `_main` with `argc/argv` in
`x0/x1`; no guest crt1). All three Swift fixtures confirm this: `tl-info`
reads them, `LC_MAIN` lands on a generated `_main` that calls the type's
`static func main()` (`_$s…$mainyyFZ`). The differences are everything
*around* that entry:

1. **A generated `_main`, not user code.** `@main` synthesises
   `_$s<Module><Type>C5$mainyyFZ`; for SwiftUI the entry additionally goes
   through the default `App.main()` implementation in the SwiftUI framework
   (`_$s7SwiftUI3AppPAAE4mainyyFZ`), which instantiates the App type from
   metadata and walks its protocol witness table before user `body` runs.
2. **Load closure is 3–4× an ObjC app's.** `swhello` still links
   `libswiftCore` alone; any Foundation/AppKit import drags in the whole
   overlay set as *weak* loads (`libswiftFoundation`, `libswiftDispatch`,
   `libswiftObjectiveC`, `libswiftMetal`, … — 14–16 `libswift*` entries for
   the AppKit/SwiftUI fixtures) plus `__swift_FORCE_LOAD_$_swiftX` undefined
   symbols that exist only to force each overlay dylib's initialisers to run.
   `tl` performs no per-library loading at all (`resolve_symbol`, `src/tl.c:104`:
   flat `dlsym` on libSystem/`RTLD_DEFAULT`); today those force-load symbols
   silently resolve to the host copy or the return-0 stub, and the overlay
   initialisers they guard never run in the guest domain.
3. **Two object systems, fused.** A Swift `NSObject` subclass is
   simultaneously a Swift nominal type (metadata, witness tables, refcounted
   heap object) and an ObjC class (`__objc_classlist` entry, `_TtC…` class
   name, `+To` thunks bridging Swift methods to ObjC IMPs — e.g.
   `…applicationDidFinishLaunching…VFTo` in the fixture's symbol table).
   Both must be instantiated, in agreement, before the first message.

## 3. The Swift runtime: three supply modes, none usable today

The prompt's “embedded/a `*.dylib`” is read here as the three real ways a
Swift runtime can be supplied to a macOS app. (There is no Mach-O concept
literally named `abcdylib`.)

### 3.1 System runtime (the common case) — virtual path, host slice only

`otool -L` shows `/usr/lib/swift/libswiftCore.dylib` (+ overlays). On this
host there is **no such file** (`ls /usr/lib/swift/libswiftCore.dylib` →
No such file; the directory holds only a few framework symlinks). The
library lives in the dyld shared cache; `dlopen` by that path succeeds and
loads the **host x86_64 slice**. Consequences:

- `tl`'s flat `dlsym(RTLD_DEFAULT, …)` *accidentally resolves* guest Swift
  imports to host-runtime functions (trace: `_$ss5print… -> host 0x7ff814…`).
  This looks like progress and is actually the split-brain failure: the host
  runtime serves **host** metadata, caches, and heap conventions, while the
  guest passes **guest** metadata pointers, guest typeref strings, and guest
  heap objects. Shared VA space makes some calls appear to work for a few
  messages before corrupting out (§5.1).
- There is no arm64 `libswiftCore` byte stream on an Intel host to interpret
  instead (shared-cache slices on this machine are x86_64). “Just load the
  system runtime as a guest image” is impossible for system-runtime apps.

### 3.2 Embedded-in-bundle copies (`Contents/Frameworks/libswift*.dylib`)

With “Always Embed Swift Standard Libraries” / back-deployment, Xcode copies
`libswiftCore.dylib` and used overlays into the bundle; load commands become
`@rpath/libswiftCore.dylib` with `LC_RPATH @executable_path/../Frameworks`.
This is the **only** mode where correct-version arm64 runtime code exists as
files the translator could map. It is still not usable today:

- `tl` is a single-image loader (globals `g_segs/g_entry_pref/…`, one slide);
  it never loads a second image, never processes a second image's chained
  fixups, exports, or `__mod_init_func` initialisers, and flat resolution
  would bind the guest's runtime calls to the *host* runtime anyway
  (§3.1) — giving two runtimes in one process, each owning half the types.
- Loading them properly means implementing per-image two-level binding
  (ordinal-scoped, not flat), image-list registration so the embedded
  runtime's add-image callback scans the *main* guest image's `__swift5_*`
  sections, and running the runtime image's initialisers before `_main` —
  i.e. agent 05's dyld-initialiser machinery generalised to N images.
  Feasible as a spike (§6, option A); it is a loader rewrite, not a flag.

### 3.3 Embedded Swift (mode, not bundle) — absent, and not a GUI path

Swift's experimental embedded mode (no runtime library, static allocation,
no dynamic metadata) would in principle let pure compute code run as guest
code with only libSystem imports. On this toolchain it does not exist as a
usable flag (`swiftc -enable-experimental-swift-embedded` and `-embedded`
are both `unknown argument` under Swift 6.1.2), and by design it excludes
ObjC/Foundation interop — it cannot express an AppKit `@main AppDelegate`
app. Recorded here only to close the reading of the prompt; **not a path to
a Swift `.app`**.

**Requirement distilled:** for any real Swift `.app`, the translator must
*provide* a Swift runtime domain — by interpreting an embedded copy (§3.2,
option A), by correctly bridging to the host runtime with metadata
translation (§6, option B), or by reimplementing the used subset in guest
memory (§6, option C). “Resolve `_$s…` names via `RTLD_DEFAULT` and call
them” (today's accidental behaviour) is the one option that is wrong.

## 4. Metadata: the sections that must be instantiated before `_main` does anything

A normal dyld launch runs the Swift runtime's image registration
(`swift_init` via `__dyld_register_func_for_add_image` / image enumeration),
which scans each image's sections and records them; types are then
instantiated lazily by accessor functions (`_$s…Ma/Mn`, `_$s…WP/Wa/Wl`,
`___swift_instantiateConcreteTypeFromMangledName`, `_swift_getWitnessTable`)
and **mutated in place** (bound metadata, caches). `tl` does none of this:
no add-image callback fires for the guest image (agent 05 lists it as
must-emulate), and the host runtime therefore never sees these sections.

| Section (segment) | Contents | Who consumes it | Breaks if ignored |
|---|---|---|---|
| `__TEXT,__swift5_entry` | Entry-point type record(s) for the image (the `@main` type) | runtime `swift_init`; generated `_main` glue | `@main` type never instantiated; entry glue reads empty/stale metadata |
| `__TEXT,__swift5_types` | Nominal type metadata pointers (templates in `__DATA_CONST,__constg_swiftt` for generics) | accessors `…Ma`, `___swift_instantiateConcreteTypeFromMangledName` | every `String`/`Array`/user-type access faults or uses the uninstantiated template |
| `__TEXT,__swift5_typeref` (+ `__swift5_reflstr`, `__swift5_assocty` in SwiftUI) | Serialised type references (compact binary encoding of mangled names) | `instantiateConcreteTypeFromMangledName` — parses *in place* at the guest VA | host runtime can parse the string (shared VA) but allocates **host-domain** metadata; guest code then dereferences host metadata at guest-compiled offsets (§5.3) |
| `__TEXT,__swift5_proto` | Protocol descriptors | `_swift_getWitnessTable`, `_swift_getProtocolDescriptor` | conformance lookup by guest pointer is meaningless to the host runtime |
| `__TEXT,__swift5_fieldmd` | Reflection field metadata | Mirror/reflection only | ignorable for a first corpus (log if hit) |
| `__DATA_CONST,__objc_classlist`, `__DATA,__objc_data/_const` | ObjC class templates for `@objc`/NSObject-subclass types (`_TtC10swdelegate11AppDelegate`) | libobjc `_objc_init` → `_objc_map_images` at dyld time; Swift runtime calls `objc_allocateClassPair` at instantiation | host libobjc: `Attempt to use unknown class` (§5.2) — the *first* observed abort |
| `__DATA_CONST,__got` Swift data imports (`_$sSSN`, `_$sypN`, `…WP`) | **Data**, not functions: metadata addresses, witness-table addresses | guest code loads the pointer and dereferences it | `tl` conflates data with code (every resolved import is treated as a callable PC, `import_name_for_pc`); guest receives a *host* metadata struct address and reads host layout with guest offsets |

Two version facts make this unforgiving: metadata *layout* is a runtime-ABI
contract (section-header/record formats change between Swift releases), so a
guest built with Swift 5.x metadata against a host 6.1 runtime is a skew
failure even before domain issues — and here the guest was built with the
*same* 6.1.2 toolchain, so the observed failures are pure domain/registration
failures, the best case. Upgrading the corpus to an older-built real app
adds skew on top.

## 5. What breaks first, per path (ordered, observed)

### 5.1 Swift CLI (`swhello`/`swmain`): the generic trampoline, call #1 onward

`tl`'s only host-call path for an unrecognised name is the generic
AAPCS64→SysV marshaller (`host_call_dispatch` tail, `src/tl.c:778ff`):
six GP args in, `rax` out. Swift's Darwin-arm64 ABI is not that:

- **Indirect results in `x8`** and **multi-value returns in `x0:x1:…`**:
  the fixture's own `_main` shows the pattern — after
  `bl _allocateUninitializedArray`, guest code does `mov x8,x1` and stores
  both halves expecting the callee's second return register; a SysV callee
  treats `rsi` as caller-saved scratch, so the guest consumes garbage.
- **Error register `x21`** for throwing functions is never captured/restored
  across the gate (and there is no EH unwinder to honour it — agent 41 §1.3).
- **Existential containers** (`Any`, any `P`): values travel as
  `(payload, metadata, witness-table)` triples across `x0/x1/x2`+stack;
  the trampoline passes the guest triple to a host function expecting the
  host triple.

Observed consequence: four host Swift calls “succeed” (trace shows plausible
args because shared VA lets the host runtime read guest strings), then the
guest faults (exit 139, no output) when it dereferences the mismatched
String/interpolation buffers. **First break: return-value domain of call
#1**, surfacing a few calls later. Fixing argument marshaling alone does not
fix this — the returned metadata/heap pointers are host-domain (§4).

### 5.2 Swift AppKit `@main AppDelegate`: guest-class registration, before AppKit

Trace (abridged):

```
call objc_opt_self(0x10ae44660) -> ret …     ; 0x10ae44660 = guest _OBJC_CLASS_$_AppDelegate template
objc[pid]: Attempt to use unknown class 0x10ae446b0
```

The compiler's `AppDelegate()` lowers to `objc_opt_self`/`_objc_allocWithZone`
on the guest class template in `__objc_data`. Host libobjc has never
registered that class (no `_objc_map_images` pass over the guest image ever
ran), so it aborts before `NSApplication.shared` is even messaged. (The
earlier top-level-code variant got one message further — the new
`try_msgsend` bridge canonicalises the SEL and `[NSApplication
sharedApplication]` succeeds — then aborted at the same wall when allocating
the delegate.) **First break: ObjC class registration for a Swift-defined
class.** Note this is *also* objcapp's first break (§1): for the delegate
shape, Swift and ObjC hit the same wall at the same instruction class; Swift
then has the metadata wall immediately behind it.

The alternative entry shape fails differently but equivalently:
`NSApplicationMain(argc, argv, nil, "AppDelegate")` (plist
`NSApplicationDelegateClassName`) makes *host* AppKit call
`objc_getClass("AppDelegate")` → `nil` in the host table → no delegate /
exception. And even if registration existed, `applicationDidFinishLaunching`
would be invoked by host AppKit through the guest IMP thunk
(`…VFTo`, an `@objc` thunk) — host code calling an arm64 IMP natively —
which needs host→guest IMP trampolines (agent 08) that do not exist yet.

### 5.3 SwiftUI `@main App`: witness-table domain, exit 126

`swui` runs furthest into *host* Swift code (the default `App.main()`), then:

```
call swift_getWitnessTable(0x10f5378bc, 0x10f53a100, 0, …)   ; guest conformance + protocol descriptors
tl-run: unsupported instruction c89ffd28 at pc=… (x0=0x7ff8…)
```

`_swift_getWitnessTable` is handed guest-domain descriptor pointers; the
host runtime returns a host-domain witness table (or interprets guest bytes
as a descriptor). The guest then calls through a table entry as if it were a
guest function pointer and the interpreter decodes host bytes as arm64.
**First break: protocol-witness domain.** Every SwiftUI/protocol-heavy path
(`App`, `View`, `Scene`, result builders) crosses this within the first
user-visible construct. There is no marshaling-only fix: the witness table
itself must be *synthesised* in a domain each side can call (§6, R6).

### 5.4 Order of walls (all paths)

1. **Registration** (dyld add-image / `__objc_classlist` / `__swift5_types`
   never processed) — breaks guest-class alloc, first §5.2.
2. **Swift-ABI trampoline** (x8/x21/multi-return/existentials) — breaks even
   runtime-free-of-ObjC code, first §5.1. (1) and (2) race depending on
   whether the first foreign call is a runtime function or an alloc.
3. **Metadata/witness domain** (§4) — breaks protocol/generic code, first §5.3.
4. **Refcount/heap domain** — `_swift_retain/release`,
   `_swift_bridgeObjectRetain/Release` on objects of the wrong domain
   (guest Swift heap obj vs host ObjC `id` vs host Swift obj) corrupt
   silently once (1)–(3) are papered over; needs the same object-domain
   registry discipline as agent 10 §4.1, extended to non-ObjC heap objects.
5. **Host→guest callbacks** — delegate `@objc` thunks, protocol witnesses,
   closures/blocks passed to Foundation/GCD/AppKit. Needs generated x86_64
   trampoline stubs + CPU-state snapshot/resume (agent 08/10 §6.5 pattern).
6. **AppKit/WindowServer brokering** — identical wall to ObjC rung 3
   (agents 17 §5, 36 rung 3); reached only after 1–5.

## 6. Requirements ladder (what “support” would actually mean)

| # | Requirement | Minimal contents | Depends on |
|---|---|---|---|
| R1 | **Loud pre-flight reject** (do this first, cheap) | At load, inventory `__swift5_*`/`__objc_classlist` sections + `_$s…`/`_swift_…` imports + `libswift*` load commands; refuse with exit 126 naming the runtime (never today's silent `RTLD_DEFAULT` accident → 139/126 deep inside). Distinguish **data imports from code imports** in the bind table (a `…Ma` accessor is code; `_$sSSN` is data) | loader only |
| R2 | **Image registration emulation** | Fire the add-image contract for the guest image: walk `__objc_classlist` (relative method lists), `__swift5_types/_entry/_proto`, `__mod_init_func`; populate translator registries (guest classes, guest types, guest protocols) keyed by guest VA. This is agent 05's callback made concrete for Swift/ObjC | 05 |
| R3 | **Swift-ABI trampoline** | Demangle-driven signature table for the runtime entry points the corpus uses (mangled name → arg/return classes incl. `x8` sret, `x21` error, multi-returns, FP returns in `v0`, existential triples); capture/restore `x8/x21` across the gate | R1's demangler (Swift mangling is a documented grammar, but private/unstable across releases — pin per-corpus) |
| R4 | **A runtime domain** — pick one (§7) | (A) guest-image `libswiftCore` interpretation, (B) host runtime + metadata translation, or (C) guest-memory shim subset | R2 |
| R5 | **Refcount/heap coherence** | Domain-tagged retain/release for: guest Swift heap objects, guest ObjC objects, host ObjC objects, host Swift objects (bridged `String`/`NSString` etc.). `bridgeObjectRetain` must classify by domain, never by dereferencing blindly | R2, agent 10 registries |
| R6 | **Callback synthesis** | Host-domain witness tables + IMP thunks: allocate host-shaped tables, fill entries with generated x86_64 stubs that snapshot guest CPU, marshal Swift-ABI ↔ SysV, enter interpreter at the guest IMP, restore. Same stub machinery for `@objc` delegate thunks and closure `invoke` pointers | R3, R5, agent 08 |
| R7 | **AppKit brokering + session** | Exactly ObjC rung 3 (agent 36): `NSApplication` proxy, WindowServer identity, run loop. Swift adds nothing new here except that R6 must already work for the delegate to receive `applicationDidFinishLaunching:` | R6 |

## 7. Runtime-domain options (R4) — feasibility per fixture

| Option | Idea | Swift CLI (`print`) | AppKit `@main` delegate | SwiftUI `@main App` |
|---|---|---|---|---|
| **A. Interpret embedded `libswiftCore`** as guest image(s) | Multi-image loader; embedded copies (§3.2) run as arm64 guest code; their libSystem/libobjc imports go through existing trampolines/bridge; version matches guest by construction | **Amber (spike):** needs N-image loader + runtime's own instruction surface (atomics/locks/TLS in `libswiftCore` will hit interpreter gaps fast) | Amber→Red: A plus R5/R6 for the delegate; the ObjC side still needs registration of the Swift-created class via the *guest* runtime's `objc_allocateClassPair` calls, intercepted | Red: SwiftUI framework is itself Swift — its host slice vs guest runtime slice is a *second* split-brain (§3.1) unless SwiftUI is also brokered as host objects via R6/R7 |
| **B. Host runtime + metadata translation** | Keep host `libswiftCore`; translate every guest metadata/witness pointer to its host-instantiated equivalent (keyed by mangled name) before crossing | Amber, narrow: builtin types only (`Int`, `String`, `Array<Any>` shapes in the fixture) are enumerable; user generics are not | Red: requires instantiating the *user's* `AppDelegate` type in the host runtime with correct layout/vtable/witnesses — that is R6 witness synthesis for an open set of types | Red/no-go: `App`/`View` conformances are user-specific by definition; host SwiftUI walking a synthesised conformance is the whole research problem |
| **C. Guest-memory shim** (agents/17 §6.2 item 5) | Reimplement the used runtime surface in `tl`: `_swift_retain/release` over guest heap words, metadata accessors returning fabricated guest metadata for builtin types, `allocateUninitializedArray` → guest allocation, `print` → host stdio bridge, etc. | **Amber — the only bounded option:** corpus-priced, whack-a-mole per mangled symbol, but each symbol is small and testable. This is the v2-stretch path agent 17 already scoped | Red until R2+R5+R6 exist; shim does not solve delegate identity/callbacks | No-go (witness synthesis is not a shim subset) |

**Classification vs. the ObjC minimal app:**

| Capability | ObjC minimal (agent 36) | Swift equivalent | Delta |
|---|---|---|---|
| Bundle launch, `LC_MAIN` entry | ✅ works today (both fixtures) | ✅ same | none |
| Host-class-only program (`objcmini`: `sharedApplication`…`terminate:`) | ✅ **exit 0 today** | ❌ no Swift analogue: even `print` needs the Swift runtime (§5.1). A Swift program that *only* messages host classes still allocs through Swift metadata first | +R3+R4 minimum |
| Guest class, own messages, no AppKit (rung 2) | ❌ red: unknown-class abort; needs R2-analogue for libobjc (`__objc_classlist` registration) — bounded, deterministic formats | ❌ red, strictly behind ObjC rung 2: needs R2 (ObjC) **and** R2 (Swift metadata) **and** R3/R5, with the two registrations agreeing on one object | +R3, +Swift-R2, +R5 |
| AppKit + guest delegate (rung 4) | ❌ red: registration + host→guest IMP trampolines (R6-ObjC) + rung-3 brokering | ❌ redder: rung 4 **plus** metadata instantiation of the delegate type, `+To` thunk IMPs, Swift refcounting of the delegate (`objc_storeStrong` + `_swift_retain` on the same object) | +all Swift Rs |
| SwiftUI declarative app | — (no ObjC analogue) | ❌ no-go spike: host SwiftUI must walk a guest type's `App`/`View` witnesses (§5.3) | unbounded until B/R6 proven on AppKit |

**Effort heuristic (for planning, not a promise):** ObjC rung 4 ≈ the
registration + IMP-trampoline project. Swift AppKit ≈ that project **plus**
a Swift-ABI trampoline (weeks, demangler-bound), **plus** a runtime domain
(option C subset: weeks-to-months coroutine, corpus-priced per symbol;
option A: a loader project), **plus** witness synthesis (new codegen, the
long pole). SwiftUI should not be scheduled off the AppKit estimate.

## 8. Proposed acceptance ladder (additions to agent 36's corpus)

Explicitly *not* rungs 6+: a separate Swift ladder, gated in order, each
self-terminating like agent 36's fixtures (fixed stdout/exit, no pointers in
goldens; GUI rungs via `TL_APP_LOG`):

- **S1 `swift-hello`** — CLI, `@main struct` + `print` of a fixed
  interpolation. Pass: byte-identical stdout, exit 0. Exercises R3+R4(C)
  on ~14 imports. (Today: 139.)
- **S2 `swift-foundation-cli`** — S1 + `Foundation` (`Date`, `URL`,
  `JSONSerialization` round-trip to fixed bytes). Pass: as S1, headless.
  Exercises overlay force-load symbols and `_swift_` bridge retain/release
  on `NSData`/`NSString` (R5). (Today: 139 at S1's calls.)
- **S3 `swift-delegate.app`** — agent 36 rung 3 window built by a Swift
  `AppDelegate` (manual `NSApplication.shared` form, no SwiftUI, no nib).
  Pass: rung-3 criteria + `delegate: didFinishLaunching` logged once,
  clean terminate ≤15 s. Exercises R2/R5/R6/R7 end-to-end. (Today: abort
  at `objc_opt_self`.)
- **S4 `swiftui-smoke.app`** — minimal SwiftUI `WindowGroup/Text` app,
  **spike-gated**: pass criteria defined only after S3; expected first
  milestone is a *loud, named* failure at witness synthesis, not a window.
  (Today: 126 at `_swift_getWitnessTable`.)

Negative fixture (all rungs): any Swift binary against a `tl` build lacking
the rung's support must exit 126 in <1 s naming the missing runtime surface
(R1) — the current accidental host-resolution behaviour (139/126 deep in
foreign code) is a FAIL by agent 36's “hang or half-start” rule.

## 9. Risks and open questions

- **Silent wrong-domain success.** §5.1's first calls *returned plausible
  values*. Any R3/R4 work must assert domain invariants (metadata pointer ∈
  expected registry) at every crossing; a stub that returns “a” pointer is
  worse than R1's reject (cf. agents/17 §7 silent-stub risk).
- **Mangling/metadata format instability.** R3's demangler and any
  option-B/C metadata fabrication pin to a Swift release's private formats.
  The corpus must record the builder Swift version per fixture (the `…`
  `_swift5_entry` image version) and the shim must refuse mismatches loudly.
- **Concurrency runtime.** Swift 6 default concurrency (`_swift_task_*`,
  executors, task-local TLS) is a second runtime surface behind the first;
  fixtures must state async-free vs. async. S1–S3 above are async-free by
  construction; real apps are not.
- **EH crossing.** Swift `throw` (x21 + `__cxa_throw`) crossing a trampoline
  into host code, or host `NSException` crossing into guest Swift, has no
  defined semantics until agent 41's Swift branch exists. Fixtures with
  `throws` at the boundary are out of S1–S3 scope by fiat.
- **Embedded-copy availability.** Option A depends on `.app`s that embed
  `libswift*.dylib`; system-runtime apps (§3.1) cannot use it on this host.
  Corpus choice therefore *decides* the option — record it per fixture
  (`otool -L` `@rpath` vs `/usr/lib/swift/`).
- **Open:** does any target corpus app actually need SwiftUI, or is
  AppKit-bridge Swift (S3) the whole commercial surface? That answer caps
  R6 at IMP thunks (tractable) instead of witness synthesis (research).

---

*Cross-references: `agents/17-frameworks-gui.md` §3.3/§6.2 (runtime wall,
v2 Swift stretch), `agents-app/36-minimal-app-corpus.md` (rung definitions
used as the comparator), `agents-app/10-msgsend-bridge.md` (ObjC bridge
whose SEL canonicalisation Swift host messages already benefit from),
`agents-app/04-crt1-start.md` (`LC_MAIN` entry contract),
`agents-app/05-dyld-initializers.md` (add-image emulation, R2's owner),
`agents-app/41-objc-exceptions.md` §1.3 (Swift `throw`).
Fixtures/builds for §1 were throwaway cross-compiles in a temp dir
(`swiftc -parse-as-library -target arm64-apple-macosx13.0`); no repo files
were added for them.*
