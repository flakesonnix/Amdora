# 17 — Frameworks and GUI: Honest Scope

**Verdict up front:**

- **v1 = CLI/console Mach-O only.** Pure C/C++ command-line executables that
  stay inside a Unix environment (files, pipes, stdio, threads, signals,
  exit codes) are feasible, with real work spent on the loader, syscall/libc
  surface, and ABI-faithful execution.
- **GUI `.app` bundles are largely infeasible in v1** — not "one more dylib
  shim away," but blocked by the Objective-C/Swift runtime split-brain
  problem, host-only arm64 framework slices that interpreted code cannot
  call directly, dyld subframework/umbrella loading, and the WindowServer
  session environment. Attempting them in v1 would consume the whole budget
  and still produce, at best, a black window.
- **v2 = Objective-C stubbing on top of a guest-side runtime emulation,**
  headless first. Real GUI (AppKit/UIKit windows on a real display) is a
  later, separately-scoped spike with a go/no-go gate — not a v1 promise.

This document defines exactly what is in, what is out, why, and the phased
roadmap. It assumes the translator interprets/emulates guest x86_64 code
and services guest imports/syscalls from translator code. If a different
execution core is chosen (e.g. ahead-of-time translation), the ABI and
runtime conclusions below still hold; only the word "interpreted" changes.

---

## 1. v1 scope: CLI/console Mach-O

### 1.1 In scope

- Single Mach-O executables (and their non- GUI dylib dependencies) run
  from a terminal: `argv`/`envp` from the host shell, stdin/stdout/stderr
  as pipes or ttys, file descriptors, working directory relative to the
  host process.
- **Pure C and C++ programs** whose imported surface is the POSIX/libc
  family: libSystem's C surface (`libsystem_c`, `libsystem_kernel`,
  `libsystem_pthread`, `libsystem_m`, etc. — see §4 on the umbrella),
  plus libc++ (`__cxa_*` ABI, exceptions/RTTI executed as guest code or
  serviced by a translator-native implementation; either way no host
  arm64 dylib is called across the boundary).
- Unix semantics the translator can service directly:
  - File I/O, `open`/`read`/`write`/`seek`/`stat`/`mkdir`/`unlink`,
    directory walking, path translation (guest paths → host paths).
  - Pipes, FIFOs, sockets (TCP/UDP at least), `poll`/`select`/`kqueue`
    event waiting mapped onto host equivalents.
  - Process basics: `fork`/`exec` only insofar as the interpreter needs
    them (v1 may restrict or stub), `getpid`, signals (`SIGINT` etc.
    delivered into guest handlers), `exit` codes, `atexit`.
  - Threads via host threads with a guest TLS/thread-state shim;
    `pthread_*` semantics, mutexes/conditions, atomics as supported by
    the execution core. (Threading is the hardest part of "CLI" and
    should be budgeted as such — it is not free.)
  - Time, randomness, locale basics, `getopt`-style arg handling is
    guest library code, not a translator concern.
- Dynamic loading *within* the CLI world: `LC_LOAD_DYLIB` for guest
  x86_64 dylibs (including the libSystem umbrella resolution, §4), one
  level of `@rpath`, weak imports resolved to zero/no-op where the guest
  tolerates it. No host arm64 dylib is ever loaded into the guest world.

### 1.2 Explicitly out of v1 (fail fast, with a clear diagnostic)

| Category | v1 behaviour |
|---|---|
| `.app` / `.framework` bundles, `Info.plist`-driven launches, `CFBundle` resource lookup | Reject at load with "GUI bundle unsupported in v1", naming the offending load command / bundle path |
| Linking AppKit, UIKit, SwiftUI, Metal, Quartz/CA, AVFoundation, WebKit, etc. | Load error identifying the framework; no partial black-window stubs |
| Guest code that imports `libobjc.A.dylib` and actually uses classes (nearly all Swift/Foundation CLI tools) | Unsupported beyond the §6 v2 stub plan; v1 may accept binaries that import libobjc symbols but never message a live object only if the loader team agrees — default: reject |
| Swift executables (`libswiftCore` runtime surface) | Out of v1 except trivial cases the core team explicitly signs off on; Swift metadata/refcounting is §3.3 |
| XPC/Mach services to system daemons (WindowServer, networkd, Keychain, `launchd` GUI session, pasteboard, TCC-backed APIs) | Out; CLI syscalls that stay in-process or in the kernel are in, daemon-mediated services are not |
| Code signing / hardened-runtime identities, entitlements, sandbox profiles | Ignored for CLI v1 (guest binaries are typically ad-hoc/test-built); never faked for GUI (§5) |

The discipline that matters: **a GUI binary must fail loudly at load time,
never halfway through `NSApplicationMain`.** A translated process that
silently no-ops window creation is worse than an honest error — it turns a
scoping decision into a debugging tarpit for every later agent.

### 1.3 v1 acceptance fixtures (proposed)

- `hello` (C, static-ish/libc only): prints, exits 0.
- File utility behaviour: read/write/seek a file, `stat` sizes/modes,
  directory listing order-insensitive equality vs. the same binary run
  natively (or vs. expected output) on an Intel reference where available.
- C++ program using iostreams, exceptions, and a thread pool; exits 0,
  deterministic stdout.
- Pipe/socket echo between two guest processes or guest+host.
- Negative fixtures: a trivial AppKit `.app` and a Metal-linked binary
  both produce the §1.2 diagnostic and a non-zero exit within milliseconds.

---

## 2. Why GUI looks allowed but is not (one paragraph each)

Frameworks present as "just dylibs with C functions" (`CG*`, `MTL*`), so a
first-pass design imagines registering handler functions per import and
moving on. Four structural facts defeat that:

1. **The host copies of the frameworks are arm64; the guest expects
   x86_64.** Host dyld will not load an x86_64 slice into an arm64 process,
   and the guest cannot call the host arm64 slice directly from
   interpreted code (§3).
2. **The interesting frameworks are object systems, not function
   libraries.** AppKit/Foundation/UIKit are Objective-C class hierarchies;
   Metal/SwiftUI are backed by ObjC objects and runtime metadata. Calling
   them means *joining the host runtime's object graph*, which the guest
   cannot do from a separate guest memory image (§3.1–3.3).
3. **Framework loading on macOS is dyld + bundle + re-export machinery**,
   not "open file, resolve symbols" (§4).
4. **GUI is a session with other privileged processes** (WindowServer,
   render/GPU services, WindowManager, TCC, launchd), keyed to the host
   process's code signature and bundle identity. A translated guest has
   neither (§5).

Any one of these is a project. Together they are why GUI is phased last.

---

## 3. The runtime wall: host arm64 slices vs. interpreted guest code

### 3.1 Calling-convention mismatch is the shallow problem

Even for a *pure C* framework function, a direct call is impossible:

- Darwin x86_64 (System V-flavoured): integer/pointer args in
  `rdi rsi rdx rcx r8 r9`, FP in `xmm0–xmm7`, struct return via hidden
  pointer in `rdi`, stack-alignment rules, x86_64 varargs with register
  save area.
- Darwin arm64 (AAPCS64 variant): args in `x0–x7`, FP/SIMD in `v0–v7`,
  struct return via `x8`, different varargs, different `long double`/
  vector rules, PAC-authenticated pointers in some contexts.

An interpreter executing guest instructions has no native stack frame to
hand to arm64 code: it would need a synthesized trampoline per imported
symbol that materializes arguments in the host ABI, runs the host
function, and converts results (including struct-by-value, `va_list`,
aliases like `bool`/enum sizes) back into guest registers/memory. That is
buildable for a *bounded C surface* — indeed it is seeding the CLI libc
work — but frameworks expose thousands of entry points with scores of
struct/union/vector shapes. The trampoline tail wags the dog.

Rosetta 2 is not a counterexample available to us: it translates the
*entire process image* to arm64 in advance, guest dylib code included, and
ships hand-written ABI thunks tuned per framework. An interpreter that
keeps guest code as x86_64 instructions has none of that machinery.

### 3.2 Objective-C: split-brain runtimes (the deep problem)

Assume the trampolines exist. Objective-C still defeats direct calls:

- **Two class tables.** `libobjc.A.dylib` keeps global state: class list,
  selector uniquing (`sel_registerName`), method caches, categories,
  protocols, associated objects. Host AppKit classes live in the *host*
  runtime's tables. Guest classes registered by guest `objc_allocateClassPair`
  calls would have to live in a *guest* runtime's tables — the translator
  would be running (or emulating) a second libobjc inside guest memory.
  Objects created by one runtime are invisible to the other: `isKindOfClass:`,
  `respondsToSelector:`, and metaclass dispatch all consult the wrong table.
- **Object layout.** An `id` is a pointer to a struct whose first word is
  `isa`, pointing at a Class in the owning runtime's heap layout. Host
  AppKit expects `isa` → host Class with host method-list format; guest
  objects have guest `isa` values meaningful only to the emulated runtime.
  There is no bit pattern that satisfies both. (This is also why "just pass
  the pointer through" corrupts silently.)
- **Messaging is signature-directed.** `objc_msgSend`,
  `objc_msgSend_stret`, `objc_msgSendSuper2`, `objc_msgSend_fpret` are not
  one function: the correct entry point and register setup depend on the
  method's type encoding (integer vs. FP vs. vector vs. struct-by-value,
  varargs) recovered from `@encode` strings in method metadata.
  Reimplementing dispatch means parsing type encodings, building a
  per-selector trampoline, and translating arguments *and* the receiver
  proxy (§6) on every message — for an API surface of tens of thousands of
  selectors, most with no complete type information in the guest binary.
- **IMP identity.** A host method's IMP is arm64 machine code; a guest
  method's IMP is x86_64 code the interpreter executes. When host AppKit
  calls back into a guest-implemented delegate/data-source method (the
  normal AppKit programming model!), the host runtime must jump to a
  trampoline that re-materializes guest registers/memory and enters the
  interpreter — re-entrancy across two stacks, two autorelease pools, two
  exception mechanisms (`@try/@catch` vs. guest `objc_exception_throw`).
- **Blocks** compound this: an `NSBlock`/`_NSConcreteStackBlock` literal
  captures guest stack/heap state and its `invoke` pointer is guest code.
  Host APIs (GCD blocks, completion handlers, `enumerateObjectsUsingBlock:`)
  expect native arm64 `invoke` functions. Passing one across requires a
  block-shaped proxy whose captures are translated — another per-API shim.
- **ARC/refcounting.** Host objects are retired by host `objc_release`;
  guest objects by emulated-runtime calls into translator-managed guest
  memory. A bridged proxy pair must keep two refcounts in agreement
  forever, through cycles, `__weak` zeroing references (host weak tables
  keyed by host addresses vs. guest heap addresses), and autorelease-pool
  pairing between two pools that drain on different schedules.

None of this is insurmountable in the abstract — §6 sketches the proxy
architecture — but it is a multi-quarter runtime project with per-framework
tail work, and it must be *correct*, not merely linking: a subtly wrong
`isa` or refcount manifests as crashes deep inside AppKit, far from the
translator bug that caused them.

### 3.3 Swift runtime: same wall, taller

Swift binaries import the Swift runtime (`_swift_retain`, `_swift_bridgeObjectRetain`,
protocol witness tables, metadata accessors `___swift_instantiateConcreteTypeFromMangledName`, etc.)
and depend on runtime-performed layout: existential containers, generic
specializations keyed by mangled metadata, class/method metadata sections
(`__swift5_typeref`, protocol conformance records), and ObjC interop for
any class touching Foundation/AppKit. The host's arm64 `libswiftCore`
cannot serve guest metadata; a translator-native Swift-runtime shim must
implement reference counting, casting (`swift_dynamicCast*`), and
protocol dispatch over guest-shaped metadata, then bridge Swift objects to
host ObjC objects for any AppKit visibility. This is strictly harder than
the ObjC problem (no stable, documented metadata FFI) and is why even
*CLI* Swift binaries are deferred in §1.2 despite "Swift hello world"
looking trivial.

### 3.4 Metal and graphics APIs

Metal's C/ObjC surface (`MTLCreateSystemDefaultDevice`, `MTLCommandBuffer`,
`MTLRenderPipelineState`, …) looks more callable than AppKit, and still
fails the v1 test:

- `MTLDevice` is a host-driver-backed object; creating one requires the
  host GPU/WindowServer stack to be live in the calling process, with
  per-process IOSurface/GPU accounting. Guest "devices" would be proxies
  (§6) serializing every command encode — a translation layer *for a 3D
  API*, whose correctness bar is pixel-level and whose surface (reflection,
  argument buffers, ray tracing, compute) dwarfs the CLI surface.
- Shaders: guest binaries ship compiled `.metallib` (AIR bytecode for a
  specific target). Host `MTLLibrary` ingestion of guest-compiled AIR
  cross-architecture is not a supported path; recompilation needs the
  original Metal *source*, which translated apps do not carry.
- Compositing is not in-process: layers are handed to CA/WindowServer,
  which owns IOSurface allocation, GPU timeouts/watchdog kills, and
  cross-process sharing by surface ID and Mach-port rights. An interpreted
  guest cannot be a first-class participant in that protocol.

Metal is therefore a v3 spike item (§6.3), gated on the ObjC/proxy work
having already succeeded — Metal's ObjC API alone forces §3.2.

---

## 4. dyld: umbrella and subframework loading is its own subsystem

Even CLI binaries depend on getting loading right; GUI multiplies it:

- **libSystem is an umbrella, not a file.** `/usr/lib/libSystem.B.dylib`
  `LC_REEXPORT_DYLIB`s dozens of `libsystem_*.dylib` sub-libraries
  (kernel, c, pthread, m, platform, blocks, …) with flattened symbol
  namespaces, `__DATA,__dyld` bindings, and coalesced/weak symbols. The
  loader must implement re-export flattening and `LC_LOAD_WEAK_DYLIB`
  optional binding correctly just for `hello` — this is in v1 scope and
  is real work, budgeted under the loader agent, not hand-waved here.
- **Frameworks re-export frameworks.** `Foundation` re-exports
  CoreFoundation; `AppKit` layers on `AppKitBase`/`HIToolbox`/`CF` …;
  `WebKit` loads subframeworks `WebCore`, `JavaScriptCore`; `Accelerate`
  loads `vecLib`/`BLAS`/`LAPACK`-family subframeworks; installation names
  look like `/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit`
  or `@rpath/Metal.framework/Metal`. A correct loader resolves
  `@executable_path`/`@loader_path`/`@rpath` chains, `Versions/Current`
  symlinks, `LC_RPATH` search order, and nested subframework-relative
  anchors. Every failure mode is arch-slice selection: host dyld sees the
  arm64 slice and loads the *host* framework (wrong world, §3); a custom
  loader sees the x86_64 slice and must then bind thousands of symbols
  whose implementations it does not have.
- **Host dyld adds gates the guest cannot pass:** code-signature
  requirement and library validation for arm64 dylibs, hardened-runtime
  flags, `LC_ENCRYPTION_INFO` handling, dyld shared-cache residency
  (most system frameworks exist *only* as dyld-cache entries on modern
  macOS — there is no file to open), and entitlement checks keyed to the
  host process identity. Translated guest processes have no valid
  signature chain for these checks even if slices matched.
- **Bundle resources are data the loader cannot synthesize:** `Info.plist`
  (`CFBundleExecutable`, `NSPrincipalClass`, `LSMinimumSystemVersion`,
  entitlements plist), compiled nibs/storyboards (arch-specific serialized
  object graphs), `.car` asset catalogs, `Helpers/` XPC binaries (each an
  x86_64 Mach-O with its own identity). WebKit/ML-style apps spawn helper
  processes that must themselves be translated and IPC-paired — a
  distributed-systems problem, not a dylib problem.

Conclusion for v1: implement loading for the CLI closure (executable +
guest dylibs + emulated libSystem umbrella) and *detect-and-reject*
anything whose load graph touches a versioned system framework. Do not
half-implement subframework resolution without the runtime to bind into.

---

## 5. WindowServer and the GUI session

Suppose §3–§4 were solved. A GUI process is still not a library client;
it is a *session participant*:

- **Event loop ownership.** `NSApplicationMain` spins a `CFRunLoop` fed by
  the WindowServer/HID event stream (mouse, keyboard, drag-and-drop,
  accessibility, IME marked text, system events). The translator's own
  loop must yield to a host run loop while guest code is blocked "in" what
  it believes is its own thread — inversion of control that deadlocks
  unless the entire interpreted call stack is resumable at message
  granularity (§6's proxy design) or the interpreter runs guest threads as
  real host threads blocked in the host run loop (which re-imports §3.1).
- **WindowServer connection.** AppKit's SkyLight layer opens a Mach
  bootstrap connection to WindowServer at first window creation,
  negotiated for the process's audit token (signature, bundle ID,
  sandbox container). WindowServer enforces session association
  (Aqua vs. loginwindow), space assignment, occlusion, and permission
  (Screen Recording/Input Monitoring TCC prompts keyed to identity).
  A translated process presents the *translator's* identity — every TCC
  prompt, attribution, and entitlement check answers for the wrong app,
  or fails closed.
- **Display/GPU plumbing.** `CGDisplay`, `IOSurface` allocation,
  `CAMetalLayer` drawable presentation, and GPU process accounting all
  involve kernel objects (IOSurface IDs, Mach ports, GPU command
  submissions) whose lifetimes are managed cross-process. Guest memory
  is interpreter-managed; kernel handles minted against host objects
  cannot be safely referenced from guest addresses without the §6 proxy
  indirection on *every* graphics resource.
- **App lifecycle services.** `NSDocumentController`, pasteboard server,
  file-open panels (which are host XPC services), printing, notifications,
  CoreServices/LaunchServices registration (bundle ID → URL schemes →
  `LSOpen` routing), Dock/activation policy (`LSUIElement`,
  `NSApplicationActivationPolicy`). Each is a daemon conversation that
  assumes a signed, bundled, host-arch executable on the other end.

This is the honest core of the matter: **a GUI app is not translated code
plus libraries; it is a new citizen of the host session.** Citizenship
cannot be emulated by the interpreter alone — at best it can be
*brokered* by a native helper process (§6.2), which is an architecture
decision with security review, not a v1 feature.

---

## 6. Roadmap

### 6.1 v1 — CLI only (this release)

Deliver §1.1, reject §1.2 loudly. Success metric: the fixture list in
§1.3 plus a corpus of real-world C/C++ CLI tools (coreutils-style, compilers
in miniature, network probes) matching native output/exit codes on the
agreed test set. Explicit non-goals, printed in user-facing docs:
no `.app`, no GUI frameworks, no Swift/ObjC-importing binaries beyond
agreed trivial cases.

Do not spend v1 effort on "just enough AppKit to show a window." A
triangle/demo window reached via §3–§5 machinery is most of the cost with
none of the compatibility.

### 6.2 v2 — Objective-C stubbing (headless)

Goal: guest **ObjC code runs** — its own classes, messages, blocks,
ARC — with framework classes present as *stubs* so logic-heavy,
display-free programs (Foundation-style CLI tools, unit-test bundles,
server-side ObjC) work. No windows, no WindowServer.

Work items, in order:

1. **Guest-side libobjc emulation.** Translator implements the runtime
   surface *in guest memory*: class/metaclass structures, selector
   uniquing table, method lists, category loading, `objc_msgSend` family
   as interpreter dispatch hooks (fast path: cache dispatch by
   (class, selector) → translated IMP; slow path: hierarchy walk). Host
   `libobjc` is never called. This is self-contained and testable:
   fixtures define classes in guest code and message them.
2. **Type-encoding-driven trampolines.** Parse `@encode` method types to
   select `msgSend`/`msgSend_stret`/FP variants and to marshal
   struct/vector/varargs arguments between guest frames. Unknown or
   unsupported encodings fail with a named diagnostic (selector + class),
   feeding a stub-coverage report rather than crashing.
3. **Object lifetime coherence (guest-only).** Guest ARC: retain/release
   implemented against guest heap words the emulator owns; autorelease
   pools as translator stacks drained at emulated `runloop`/return
   boundaries; `__weak` zeroing via a translator weak table keyed by
   guest address. No host objects exist yet, so this is pure bookkeeping.
4. **Framework stubs as guest classes.** Implement a *subset*
   `Foundation` (string/array/dictionary/file-manager/date/formatter
   classes the corpus needs) as translator-native or guest-written
   classes registered in the guest runtime, plus no-op/plausible-return
   stubs for AppKit/UIKit symbols so binaries *link and start* in headless
   tests (e.g. logic tests extracted from an app). Stub returns must be
   documented as semantically hollow — `NSApplication` in v2 never opens
   a display connection; it answers `sharedApplication` with a stub whose
   `run` returns immediately or errors, by configuration.
5. **Swift runtime shim (stretch within v2).** Guest-memory
   metadata/refcount/cast implementation sufficient for Swift *CLI*
   programs using only the standard library, per §3.3. Gate on corpus
   demand; do not let it block item 4.

Exit criteria for v2: agreed ObjC/Foundation CLI corpus passes;
stub-coverage tooling reports exactly which selectors are stubbed vs.
unimplemented; GUI binaries still fail fast (now with a finer-grained
message: "linked AppKit — v2 is headless").

### 6.3 v3 (spike, not a commitment) — brokered GUI feasibility

Only after v2, run a time-boxed spike to answer go/no-go with evidence:

- **Broker-process architecture:** a native arm64 helper owns all host
  AppKit/Metal objects; the translator talks to it over IPC with a
  *schema-level* message protocol (selector, type-encoded args, proxy IDs
  for object identity) — never raw pointers. The spike measures: can one
  window with one button and one Metal triangle be presented, evented,
  and closed acceptably? What per-message overhead and marshalling
  surface (pasteboard, accessibility, IME) does the corpus require?
- **Identity problem:** document whether the broker (presenting the
  translator's signature) vs. per-app re-signing can satisfy WindowServer,
  TCC, and entitlement checks well enough for *any* real app, and what
  user-facing honesty ("running as TranslatorProxy") that requires.
- **Kill criteria (pre-agreed):** if the spike needs per-selector hand
  shims for the top-N AppKit selectors beyond the time box, or if
  WindowServer/TCC identity cannot be presented truthfully, GUI stays
  out of scope and v2-headless becomes the product ceiling. Revisit only
  on a changed execution core (e.g. whole-image AOT translation in the
  Rosetta category).

### 6.4 What "feasible" would require changing (for future readers)

GUI becomes a v1-shaped problem only if at least one premise changes:
(a) execution core becomes whole-process binary translation with native
arm64 codegen for guest code (Rosetta-class — a different product);
(b) host offers a supported cross-arch framework ABI (it does not);
(c) scope narrows to *remote/headless rendering* — guest draws into an
offscreen buffer the translator composites itself, no WindowServer
citizenship (a possible v2.5 experiment for test/screenshot use, explicitly
not interactive GUI).

---

## 7. Risks and open questions

- **Corpus creep:** "just one Foundation class" requests will arrive
  immediately; §6.2's coverage tooling exists to price each one. Freeze
  the v1 corpus list before implementation starts.
- **Threading × run loops:** even CLI `kqueue` usage plus threads strains
  the interpreter sooner than GUI does; validate early (§1.3 fixtures).
- **Silent stub semantics:** v2 stubs that return plausible-but-wrong
  values (`CGRectZero` windows, empty strings) can make tests pass
  vacuously. Prefer loud failures (trap with selector + class) for any
  stub whose real semantics affect control flow, and log every stub hit.
- **Signing/TCC ethics (§5):** never present a guest app's identity to
  host security services. If brokered GUI (§6.3) is ever built, it runs
  visibly as the translator/broker, with user consent — no impersonation.
- **Open:** does the v1 corpus need `fork/exec` of guest children, or is
  single-process execution enough? Does any target CLI tool require
  `libobjc` symbols at load (weak-bind tolerance)? What is the agreed
  reference for "matches native" on a machine without Intel hardware
  (recorded golden outputs vs. Rosetta runs)? Loader/syscall agents to
  answer; this doc's scope holds either way.

---

## 8. Summary table

| Capability | v1 | v2 | v3 spike |
|---|---|---|---|
| C/C++ CLI Mach-O, libc/libSystem surface | ✅ core deliverable | ✅ | ✅ |
| Multi-threaded CLI, sockets, signals | ✅ (budgeted, hard) | ✅ | ✅ |
| Guest ObjC classes/messaging (own runtime emulation) | ❌ reject | ✅ headless | ✅ |
| Foundation subset (strings, collections, files) | ❌ | ✅ stubbed subset | ✅ |
| Swift CLI (stdlib only) | ❌ | stretch | ✅ |
| AppKit/UIKit/Metal linked binaries | ❌ loud reject | headless stubs only | broker spike |
| Interactive GUI on real display via WindowServer | ❌ | ❌ | go/no-go undecided |
| Host arm64 dylibs called from interpreted code | never (by design) | never (proxies/IPC only) | broker process only |

**One-line scope statement for the roadmap:** *v1 translates console
programs; v2 teaches the translator Objective-C well enough to run
headless logic; real GUI windows are neither promised nor stubbed
deceptively — they are a later, evidence-gated decision.*
