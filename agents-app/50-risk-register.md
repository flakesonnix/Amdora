# 50 — Risk Register: Opening a Real `.app`

**Agent 50/50 · TranslationLayer `agents-app` series · Final synthesis**

Scope: what stands between today's translator and launching a real,
arm64-only macOS `.app` on an Intel x86_64 Mac. Direction matters and is
fixed throughout: **guest = arm64 Mach-O interpreted by `tl`; host = native
x86_64 process** (macOS 15.8.5-class Intel host, per `README.md`). This is
the inverse of Rosetta 2 in every particular that follows.

**Verdict up front:**

- **NO-GO for GUI `.app` support as a shipped feature.** Not "not yet
  stubbed" — blocked by six structural risks (R-01…R-06) below, each of
  which survives even a perfect instruction interpreter. Any one of them
  is a project; together they are a different product.
- **GO only for a time-boxed broker spike** (§4) with pre-agreed kill
  criteria, and for the current honest behaviour: reject `.app`/AppKit/
  Metal-linked binaries loudly at load.
- A demo window does **not** count as success. "Opening a real `.app`"
  (§1) means cold-launch, window, render, input, re-render, quit — on a
  *third-party* app, repeatedly, without impersonating it (§3, R-02/R-06).

---

## 1. Baseline, definitions, scale

Current state (`README.md` "What works / what doesn't", agents 06–09, 17):
`tl` is a per-instruction **interpreter** (no block cache/JIT yet,
~10–50× slowdown noted), maps guest segments into a slid reservation,
applies chained fixups (formats 1/2/6/9/12) and classic binds against the
host's x86_64 libSystem via `dlopen`/`dlsym`, and marshals AAPCS64 →
x86_64 SysV for known host calls (FP/struct-by-value only partially).
Explicitly absent: GUI bundles, ObjC/Swift runtime code, GCD/blocks,
`pthread_attr` contents, TLS destructors, arm64e PAC (stripped/no-oped),
and "a full crt1/dyld runtime beyond `LC_MAIN` register entry." Every
risk below is measured against that baseline, not a hypothetical JIT.

**"Real `.app`" (the bar for any GO):** a named, third-party, arm64-only
(non-universal — a universal binary runs its native x86_64 slice and
needs no translator) bundle, launched cold, that shows its main window
with real content, accepts keyboard/mouse input and renders the result,
handles quit/reopen, and does so N≥20 times without a translator-caused
crash or hang. Toy programs built to please the translator are scored
separately as fixtures, never as corpus evidence.

**Scales.** *Likelihood* = probability the risk bites a typical modern
arm64-only `.app` (ObjC and/or SwiftUI/AppKit, blocks/GCD, system
frameworks from the dyld shared cache), assuming competent work on the
surrounding parts. *Impact*: **Blocker** = cannot open/run; **Critical**
= runs unsoundly/unsafely or corrupts; **Major** = degraded to the point
of rejecting the corpus.

| ID | Risk | Likelihood | Impact |
|---|---|---|---|
| R-01 | Split-brain Objective-C runtimes | Certain | Blocker |
| R-02 | WindowServer identity / session citizenship | Certain | Blocker |
| R-03 | dyld shared-cache classes (no files to load) | Certain | Blocker |
| R-04 | IMP native calls, both directions | Certain | Blocker |
| R-05 | Metal (objects, shaders, GPU, presentation) | High* | Blocker (for Metal apps) |
| R-06 | TCC attribution — prompts name the wrong app | Certain | Critical |
| R-07 | No crt1/dyld/GCD entry path into the app | Certain | Blocker |
| R-08 | Swift runtime (mixed ObjC/Swift corpus) | High | Blocker (for Swift apps) |
| R-09 | Security model: signing/entitlement fiction | Certain | Critical |
| R-10 | Helpers, XPC, private daemons, bundle services | High | Major–Blocker |
| R-11 | Performance: interpreter × proxy overhead | Certain | Major |

\* Metal likelihood is High rather than Certain only because a minority
of productivity apps draw entirely in AppKit/CoreGraphics — and several
"AppKit" apps still spin up `CAMetalLayer`s. For any app that links
Metal, impact is a blocker.

---

## 2. The risks

### R-01 — Split-brain Objective-C runtimes

**What breaks.** macOS frameworks are not function libraries; AppKit,
Foundation and UIKit are ObjC class hierarchies serviced by the *host*
runtime's global tables (class list, selector uniquing, method caches,
categories, protocols, associated objects, `__weak` tables, autorelease
pools). Guest code, serviced by anything `tl` does, lives in a *second*
runtime in guest memory. The two tables cannot agree: an object created
by one is invisible to the other's `isKindOfClass:`/`respondsToSelector:`,
its `isa` word points at a Class struct in the wrong heap layout, and
method dispatch consults the wrong method cache. There is no bit pattern
for `isa` that satisfies both runtimes; "pass the `id` through" corrupts
silently, deep inside AppKit, far from the translator bug that caused it.
Normal AppKit programming (delegates, data sources, target–action,
KVO `isa`-swizzling into dynamic subclasses, blocks as arguments)
exercises both runtimes on every event-loop turn. ARC doubles the pain:
two refcounts per bridged object must stay in agreement forever, through
cycles, zeroing weak references (keyed by host address on one side,
guest address on the other) and two autorelease pools draining on
different schedules.

**Likelihood Certain · Impact Blocker.** Every real `.app` that links
AppKit/Foundation — i.e. the corpus definition — creates guest classes,
receives host objects, and messages both ways.

**Mitigation (only plausible shape).** Never share a runtime. Either
(a) emulate libobjc entirely in guest memory and make host frameworks
*guest classes* implemented as translator stubs — this yields headless
logic only (agent 17 §6.2), no windows; or (b) a **native broker
process** owns all host ObjC objects and the translator speaks to it by
IPC with opaque proxy IDs, selector names and type-encoded arguments —
never raw `id`s, never guest `isa`s (see §4 architecture C). Proxy pairs
need a translator-owned bridge table reconciling retain/release,
`__weak` zeroing callbacks and pool drains — and that table is itself a
correctness-critical subsystem, not a shim.

**Residual / kill signal.** If the design requires guest objects' `isa`
to be meaningful to host AppKit (or vice versa), stop: that is the
split-brain bug wearing a fix. If bridge-table coherence cannot be
demonstrated under stress (Gate G1, §3), GUI is no-go.

---

### R-02 — WindowServer identity and session citizenship

**What breaks.** On the Intel host, x86_64 AppKit *can* open a
SkyLight/CGS connection to WindowServer — but the connection is
negotiated for the calling process's audit token: pid, uid, code
signature, bundle ID and responsible process. That process is `tl`
(or a broker), full stop. WindowServer/tccd therefore attribute every
window, space assignment, occlusion decision, activation/Dock identity
and permission check to the translator, while the guest app expects to
be itself: its own `NSUserDefaults` domain (keyed by *its* bundle ID),
document types, URL schemes, `LSUIElement` activation policy, sandbox
container (`~/Library/Containers/<guest-bundle-id>`), and
LaunchServices registration. Presenting the guest's identity to these
services means impersonating a signed bundle we do not own — both
technically impossible to do truthfully (no API mints another binary's
audit token) and a red line (agent 14 §8, §13). Presenting our own
identity honestly means the app runs as "TranslationLayer": wrong
defaults domain, wrong Dock presence, notifications and file panels
attributed to us, and any feature keyed to bundle identity silently
misbehaving.

Layered on top: `NSApplicationMain` must yield the *guest* main thread
to a host `CFRunLoop` fed by WindowServer/HID events (mouse, keyboard,
IME marked text, drag-and-drop, accessibility). The interpreter's guest
call stack is not resumable at message granularity; either guest threads
become real host threads blocked inside the host run loop while their
interpreter frames are suspended (re-importing R-01/R-04), or the run
loop is emulated polling a broker — latency- and semantics-risky
either way.

**Likelihood Certain · Impact Blocker.**

**Mitigation.** Broker process owns the (single, honestly-labelled)
WindowServer connection; per-guest state that is *data* — defaults
domain contents, document/UIScheme/asset lookup from the guest's
`Info.plist` — is brokered and translated explicitly, labelled in UI as
running "via TranslationLayer" under the guest's name as *content*, not
as kernel identity. Guest helper processes (R-10) each need their own
translated instance paired over IPC.

**Residual / kill signal.** If the requirement is written as "indistinguishable
from a native launch," it is unachievable honestly → automatic NO-GO
(Gate G2). If users cannot tell which app a TCC prompt or notification
belongs to, likewise.

---

### R-03 — dyld shared-cache classes: there is no file to load

**What breaks.** Modern macOS keeps system frameworks resident in the
**dyld shared cache** (`/System/Library/dyld/dyld_shared_cache_x86_64`
on the Intel host); there is no per-framework dylib file for the loader
to open, select a slice from, or `dlopen`. The x86_64 class
implementations exist only as host-dyld-managed cache images owned by
the host runtime. For the guest, every framework class is an import
bind (`_OBJC_CLASS_$_NSApplication`, metaclasses, protocol and selector
references in `__objc_classrefs`/`__objc_selrefs`/`__objc_protolist`)
whose target is a cache-resident x86_64 Class struct — callable only by
native host code in the host runtime, never by interpreted guest code.
Chained fixups make the coupling tighter: cache-relative pointer
formats (`DYLD_CHAINED_PTR_ARM64E_SHARED_CACHE` & family) are explicitly
rejected by the current loader (agent 06 §7.3/§11), and "just extract the
arm64 cache and interpret AppKit itself" means interpreting tens of
thousands of framework methods at 10–50× slowdown while WindowServer
still belongs to the host — plus redistribution of Apple framework
binaries is not permitted (agent 11 §8). Umbrella/subframework
re-export flattening (Foundation→CoreFoundation, AppKit layers,
WebKit→WebCore/JavaScriptCore), `Versions/Current` symlinks,
`@rpath`/`@executable_path` chains and weak-definition coalescing are
real but secondary: solving loading without R-01/R-04 buys nothing.

**Likelihood Certain · Impact Blocker.**

**Mitigation.** In the broker architecture (R-01b) the loader never loads
frameworks at all: guest class *names* and selector names cross IPC; the
broker resolves them against its own host runtime where dyld has
already done the cache work. Guest-side binds for class references
resolve to translator-owned proxy slots, not cache addresses. Add a
loader audit pass: for each corpus app, enumerate its full dyld closure
and classify every bind as C-function (trampolinable today), class/data
(proxy-only), or shared-cache-format fixup (reject loudly) — the counts
size the broker's schema before any code is written.

**Residual / kill signal.** Any design step that `dlopen`s, maps or
interprets a shared-cache slice, or binds a guest slot to a host Class
address, is a NO-GO trigger. Private-SPI classes with no exported symbol
(the long tail of every real app) have no bind to resolve at all —
broker coverage must be measured, not assumed (Gate G3).

---

### R-04 — IMP native calls, in both directions

**What breaks.** This is where R-01 becomes concrete machine code, and it
fails both ways:

- **Guest → host.** `objc_msgSend` is not one function: the correct entry
  point (`objc_msgSend`, `_stret`, `Super2`, FP/vector variants) and
  register setup depend on the method's `@encode` type string — integer
  vs. FP vs. struct-by-value vs. variadic. AppKit's staples are exactly
  the hard cases: `struct`-returning geometry (`NSRect`/`CGRect` family,
  hidden `x8` pointer in AAPCS64 vs. SysV hidden first arg), FP returns,
  and `objc_msgSendSuper2` whose superclass argument points into the
  *guest* class graph. The existing trampolines (`__stubs`→GOT→dispatch,
  `x0–x7` forwarding, `pc := x30`) move integers for known C signatures;
  they know nothing of selectors, receivers-as-proxies, or per-selector
  type encodings, and most private selectors ship no complete encoding
  in the guest binary at all.
- **Host → guest (the killer).** AppKit's programming model is callback:
  delegates, data sources, target–action, completion blocks. When host
  AppKit invokes a guest-implemented method, the host runtime performs a
  **native call to the IMP** — an address in guest memory holding arm64
  bytes. Native x86_64 execution there is immediate corruption; the
  interpreter is never entered. Serving this requires *reverse
  trampolines*: synthesized native (x86_64) IMP stubs, generated **per
  method signature**, that marshal SysV→AAPCS64, enter the interpreter
  on the correct guest thread/stack, run guest code, marshal back, and
  survive exceptions crossing the boundary (`@try/@catch` vs. guest
  `objc_exception_throw` vs. C++ exceptions), all while two autorelease
  pools and two TLS/errno cells disagree about which thread they are on.
  IMP *identity* also matters (`method_getImplementation`, swizzling,
  KVO): a guest-visible IMP and a host-visible IMP for "the same" method
  are different addresses in different worlds.

**Likelihood Certain · Impact Blocker.** A window with no callbacks is a
screenshot, not an app; the first button click exercises host→guest IMPs.

**Mitigation.** Per-selector typed trampoline generation driven by type
encodings recovered from host runtime metadata (broker side, where they
exist) plus SDK headers, with loud named failures for unknown encodings;
reverse IMPs minted by the broker IPC layer as schema-level callbacks
(broker calls translator with proxy ID + selector; translator enters
guest code) rather than raw function pointers ever crossing. Blocks get
the same treatment (block-shaped proxies with translated captures) —
agent 17 §3.2. qsort-style host→guest C callbacks remain a smaller,
known instance of the same machinery.

**Residual / kill signal.** Hand-written per-selector shims do not
scale to tens of thousands of selectors. If Gate G4's corpus needs
hand-shimming beyond the spike's time-box, or signature recovery fails
for common AppKit selectors (`NSRect`-returning, variadic `NSLog`-family,
super sends), the spike has answered: NO-GO.

---

### R-05 — Metal

**What breaks.** Four independent failures, any of which suffices:
(1) `MTLDevice` and friends are ObjC objects backed by the host GPU
stack (Intel iGPU/AMD drivers on the Intel host) — guest "devices" are
proxies serializing every command encode across IPC, with pixel-level
correctness required; (2) guest binaries ship compiled **`.metallib`
(AIR bytecode targeted at Apple-silicon GPUs)** — host ingestion of
foreign-target AIR is not a supported path, and the Metal *source* the
app was compiled from is not shipped, so recompilation is impossible;
(3) feature asymmetry: argument buffers, mesh shading, ray tracing and
Apple-GPU performance characteristics have no Intel counterpart to
translate *to*, and the Intel Metal driver/feature set is frozen with
the Intel OS; (4) presentation is cross-process (IOSurface IDs, Mach
rights, `CAMetalLayer` drawables, GPU watchdog/accounting in
WindowServer/CA) — an interpreted guest cannot be a first-class
participant, only a proxied supplicant, and per-encode IPC overhead
meets R-11's latency budget immediately.

**Likelihood High · Impact Blocker for Metal-linked apps.**

**Mitigation.** None inside the translator. Offscreen rendering into a
translator-owned buffer (agent 17 §6.4c) is a legitimate *test/screenshot*
experiment, explicitly not interactive GUI. Brokered Metal means the
broker encodes on behalf of the guest using *broker-shipped* shaders —
i.e. reimplementing the app's renderer, which is not translation.

**Residual / kill signal.** Gate G5 is per-app: if the reference corpus's
rendering path touches Metal (including via `CAMetalLayer`), and the
host driver rejects the guest library or feature set, those apps are
NO-GO even if AppKit brokered GUI passes every other gate. Do not let a
Metal failure be discovered after the AppKit investment.

---

### R-06 — TCC: every prompt names the wrong app

**What breaks.** TCC grants (Camera, Microphone, Screen Recording,
Accessibility, Input Monitoring, Full Disk Access, Automation/Apple
Events, Location, Photos, Local Network…) are keyed to the responsible
process's identity — bundle ID, signing identity, audit token. Guest
code runs under `tl`'s (or the broker's) identity, so: prompts display
the translator's name for a guest's request; a grant the user intended
for one guest silently arms *every* future guest (and the translator);
the guest's own `NS*UsageDescription` strings in its `Info.plist` are
never shown because TCC never reads them; and APIs fail closed in ways
the guest cannot distinguish from denial. The mirror hazard is worse:
guest-declared entitlements and usage descriptions displayed as if
granted would mislead users (agent 14 §6.1/§9) — they are untrusted
claims by the guest author, with zero kernel weight, because `tl`
mmap's the file itself and AMFI/Gatekeeper never evaluate the guest.

**Likelihood Certain · Impact Critical** (security/UX correctness, and a
user-trust blocker even where the app technically runs).

**Mitigation.** Broker-mediated TCC only: guest-reachable TCC-gated APIs
default-deny behind per-guest, per-capability consent stored **by guest
content hash** (agent 14 §7.2 GuestGate), prompts visibly naming both
the guest (as content) and the translator/broker (as the responsible
identity), minimum-TCC host process, and no guest code ever in the UI
process. Never mint, borrow or fake grants; never strip quarantine.

**Residual / kill signal.** If a required flow needs the guest itself to
be the TCC-responsible identity (e.g. Accessibility-driven automation
attributed to the guest), that flow is NO-GO, and the user-facing copy
must say so. Any design that pipes guest calls straight to host TCC APIs
fails Gate G6 outright.

---

### R-07 — No entry path: crt1, dyld runtime, GCD, blocks

**What breaks.** Even with frameworks solved, a real `.app` entry is not
`LC_MAIN` with argc/argv (today's supported path): it is dyld running
`__mod_init_func` initializers and `+load` methods, registering C++
exception frames (`__eh_frame`, `_Unwind_*`), setting up TLS destructors,
then `NSApplicationMain` → `CFRunLoop` on the main thread, with
**libdispatch/GCD `dispatch_main()`** draining the main queue. Blocks are
load-bearing throughout AppKit (completion handlers, enumeration,
animation) and GCD is absent today; a block literal's `invoke` pointer is
guest code that host APIs would call natively (R-04 again), and its
captures reference guest stack/heap. `NSApplicationMain` returning at
all means the guest main thread blocked in a *host* run loop while its
interpreter stack is suspended (R-02) — deadlock unless the whole
execution model supports it.

**Likelihood Certain · Impact Blocker.**

**Mitigation.** Guest-side emulation of the runtime entry slice
(initializers, `+load`, exception registration, TLS destructors) as a
prerequisite workstream scored on its own fixtures *before* any GUI
spike; GCD main-queue and block-proxy machinery designed with R-04's
reverse trampolines, not bolted on.

**Kill signal.** If the reference corpus cannot reach a stable idle
event loop headlessly (Gate G0/G4 fixtures), GUI work has no foundation
to stand on.

---

### R-08 — Swift runtime (corpus reality)

**What breaks.** A large share of modern `.app`s are Swift or mixed
Swift/ObjC. Swift binaries import the Swift runtime (retain/release over
guest-shaped metadata, existential containers, protocol witness tables,
runtime layout/casting) and interop with ObjC for anything touching
Foundation/AppKit. The host's x86_64 `libswiftCore` cannot serve guest
metadata from a separate guest memory image — same split-brain as R-01,
with *no stable documented metadata FFI* to build trampolines against,
and SwiftUI (pure Swift, metadata-driven) is strictly worse.

**Likelihood High (corpus-dependent) · Impact Blocker for Swift apps.**

**Mitigation.** Guest-memory Swift-runtime shim sufficient for the
corpus's actual metadata surface, gated on corpus demand; SwiftUI apps
are out until that exists and is measured. At minimum, inventory the
reference corpus's Swift surface (Gate G0) so the NO-GO scope is stated
per-app, not discovered per-launch.

---

### R-09 — Security model: the guest signature is fiction here

**What breaks (adversarially).** `tl` maps the guest file itself; AMFI,
Gatekeeper, library validation and guest entitlements are never invoked
for the guest (agent 14 §1–§2). A translated `.app` therefore runs with
the host process's privileges, TCC grants (R-06), keychain access group
and network attribution, while its own sandbox/entitlement claims are
ignored. Shipping GUI support without per-guest worker isolation,
broker mediation and per-hash consent (agent 14 §11) means shipping a
notarized loader for arbitrary downloaded code — including every
quarantined arm64 malware sample Gatekeeper would have stopped. The
parser/translator consuming attacker-controlled Mach-O is itself the
most exposed component (R2 in agent 14's catalogue).

**Likelihood Certain (by construction) · Impact Critical.**

**Mitigation.** Agent 14 §11 architecture, non-negotiable for any GUI
tier: UI process (no guest code, no Mach-O parsing) → broker (consent,
mediation) → disposable per-guest worker (JIT entitlement only there,
Seatbelt profile, rlimits, scrubbed env). GuestGate per-hash consent,
fd-bound loading hygiene, fuzzed parser, default-deny exec/network/
ambient-file mediation.

**Kill signal.** Any GUI design that runs guest code in the UI/broker
process, treats guest entitlements as grants, or waives consent for
downloaded bundles fails Gate G6 → NO-GO for shipping, however well the
window renders.

---

### R-10 — Helpers, XPC, daemons and bundle services

**What breaks.** Real apps are process *families*: `Helpers/` XPC
services, WebKit `GPUProcess`/`NetworkProcess`, Sparkle updaters, ML and
media helpers — each an arm64 Mach-O needing its own translated instance
and IPC pairing (a distributed-systems problem, not a dylib problem).
Daemon conversations (pasteboard, fontd, `distnoted`, printing,
notifications, LaunchServices/`LSOpen` routing, file panels as XPC
services) assume a signed, bundled, host-arch peer. Bundle machinery
itself — `Info.plist` principal class, compiled nibs/storyboards,
`.car` asset catalogs (serialized object graphs the *host* runtime must
ingest), login items, URL-scheme registration — is data the loader
cannot synthesize and identity the broker cannot truthfully present
(R-02).

**Likelihood High · Impact Major to Blocker** (single-binary utilities
escape it; essentially no real-world `.app` does).

**Mitigation.** Corpus inventory must count helper/XPC surface up front;
broker implements the *common* daemon conversations as schema-level
services with loud failures elsewhere. Budget helpers as additional
translated processes with the same GuestGate/worker treatment.

---

### R-11 — Performance ceiling

**What breaks.** The interpreter's per-instruction dispatch (README:
~10–50× slowdown) meets an event-driven workload: animations at 60fps,
Metal command encoding (R-05), text layout, and per-message IPC proxy
round-trips (R-01) on the same thread that must also run guest code.
Even a *correct* brokered GUI can miss frame budgets, trip watchdog
timeouts, and feel unusable — correctness gates pass, product fails.
A JIT/block-cache core (agent 19 roadmap) changes this row's numbers
but none of R-01…R-10.

**Mitigation.** Benchmarks are a gate (G7), not an afterthought:
cold-launch time, event-to-pixels latency, and sustained frame rate on
the reference corpus, on the slowest supported Intel host. If the
interpreter cannot meet them, the JIT is a prerequisite, and GUI scope
must wait for it — stated now so it is not discovered mid-spike.

---

## 3. Go / no-go gates

All gates are **pass/fail with evidence**, evaluated in order. Failing an
early gate stops spending on later ones. "Demo window" evidence is
inadmissible at every gate; the reference corpus (named up front, §1
definition) is the only admissible evidence.

| Gate | Pass criteria (evidence required) | On fail |
|---|---|---|
| **G0 — Corpus & inventory** | 3–5 named real arm64-only `.app`s chosen; per-app inventory recorded: dyld closure & bind classification (C / class / cache-format), selector & callback count, Swift/blocks/GCD/Metal surface, helpers/XPC, TCC APIs, entitlements claimed. | STOP. No corpus, no spike. |
| **G1 — Split-brain coherence** | Headless round-trip proven: guest class messaged by translator-side code **and** host-owned object messaged from guest code, under a proxy/bridge design with no raw `id`/`isa` crossing; refcount/weak/autorelease coherence under churn + cycle fixtures; zero silent-corruption failures in ≥10⁴ bridged messages. | NO-GO GUI. (Headless guest-only ObjC emulation may still proceed independently.) |
| **G2 — Identity honesty** | WindowServer connection, Dock/activation, defaults domain and notifications function while *visibly* attributed to the translator/broker; guest name shown only as labelled content; no impersonation of guest signature/bundle to any OS service. Written requirement "indistinguishable from native" = automatic fail of this gate. | NO-GO GUI (by policy, not by effort). |
| **G3 — Loading & cache** | Loader + broker resolve the corpus closures with **zero** shared-cache slices loaded/mapped/interpreted and zero guest slots bound to host Class addresses; every unresolvable private selector fails loudly by name in the coverage report. | NO-GO for apps whose closure needs it; re-scope corpus or stop. |
| **G4 — IMPs both ways** | Delegate/data-source/target–action callbacks, block arguments (enumerate/complete), GCD main queue, and one `NSRect`-returning + one variadic selector exercised end-to-end (host→guest and guest→host) on the corpus apps; exceptions/`@try` crossing the boundary behave; no deadlock in ≥100 quit/reopen cycles. Hand-shim count reported; if > spike time-box, fail. | NO-GO. |
| **G5 — Metal (per app)** | For each corpus app touching Metal: library ingestion, pipeline creation and one rendered frame **pixel-compared** against a native reference on the Intel host GPU. | Those apps NO-GO (documented per-app), regardless of other gates. |
| **G6 — Security & TCC** | Agent-14 §11 separation implemented (UI never parses/executes guest; broker-mediated, default-deny capabilities); GuestGate per-hash consent incl. quarantine handling; TCC prompts name the responsible identity truthfully; red lines (§13 of agent 14) verified by checklist + fuzzed parser runs. | NO-GO for shipping anything beyond local dev mode. |
| **G7 — Performance & stability** | Corpus apps meet pre-agreed budgets (cold launch, event→pixel latency, frame rate, CPU) on the slowest supported Intel host; §1 bar (20 clean launches/app incl. quit/reopen) met. | NO-GO until JIT/core work closes the gap; do not waive by lowering the bar silently. |

**Decision rule:** GUI support ships only if **G0–G4 and G6–G7 all pass**
and G5 passes for every app claimed as supported. A partial pass yields
a partial, honestly-labelled claim ("these N apps, headless/logic only",
"offscreen rendering for tests") — never a generic "`.app` support"
banner. Any red-line violation (impersonation, guest code in the UI
process, entitlements-as-grants, cache-slice loading) is an immediate
NO-GO irrespective of other gates.

---

## 4. Architecture options, scored against the register

| Option | Shape | Verdict |
|---|---|---|
| **A. In-process host AppKit** | `dlopen` host x86_64 frameworks into `tl`; guest binds straight to host classes/IMP machinery. | **Reject.** Is R-01+R-03+R-04 in their worst form: raw `isa`, native calls into guest IMPs, cache addresses in guest slots. |
| **B. Guest libobjc emulation + stubs** | Emulate the ObjC runtime in guest memory; framework classes as translator stubs (agent 17 §6.2). | **GO as its own headless-logic milestone** (Foundation-style CLI, app logic tests). Explicitly *not* GUI: `NSApplication` stub never opens a display connection. |
| **C. Native broker process** | Broker owns all host ObjC/AppKit/Metal objects + WindowServer; translator ↔ broker IPC with proxy IDs + type-encoded schema (R-01b, R-04). | **Only plausible GUI path.** Subject to Gates G0–G7; spike-sized first (one window, one button, one callback, quit cleanly). |
| **D. Offscreen/headless rendering** | Guest draws into translator-owned buffers; no WindowServer citizenship (agent 17 §6.4c). | Legitimate experiment for screenshots/tests. Must never be marketed as interactive GUI. |
| **E. Interpret the arm64 frameworks** | Load guest slice's system frameworks (from cache/IPSW) and interpret AppKit itself. | **Reject.** Redistribution-prohibited binaries, 10–50× on the framework hot path, R-02/R-06 untouched, R-05 worse. |

---

## 5. Recommendation and open evidence

**Recommendation:** NO-GO for shipping GUI `.app` support; GO for
(i) keeping the loud load-time rejection, (ii) Option B headless ObjC as
a separately-gated milestone, and (iii) a time-boxed Option C spike
scoped to Gates G0–G4 with G5 inventoried up front — budgeted as an
*experiment to produce a kill/continue decision*, not as feature
delivery. The spike's deliverable is the gate evidence table, filled
with measurements from the reference corpus, not a window.

**Evidence to collect before any GUI hour is spent** (each item prices a
risk above): per-app dyld-closure/bind classification (R-03); selector
and callback counts with type-encoding availability (R-04); Metal/load
surface incl. `CAMetalLayer` (R-05); TCC API usage (R-06); helper/XPC
count (R-10); Swift/blocks/GCD surface (R-07/R-08); and a same-machine
performance baseline for interpreted event-loop code (R-11). If that
inventory shows the corpus needs hand-shims, Metal shaders, or guest
identity in security services, the honest answer is already NO-GO —
record it, and keep the product at its real ceiling: **arm64 CLI
binaries, today; headless ObjC logic, next; real GUI windows only on
evidence, never on optimism.**
