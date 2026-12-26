# 19 — Event Loop: Host `[NSApp run]` vs. Guest CFRunLoop / GCD Main Queue

**Verdict up front:**

- **Exactly one real loop exists: the host main thread's `CFRunLoop`,
  running inside host `-[NSApplication run]`.** When guest `main` calls
  `[app run]` through the outbound trampoline, the host call runs natively
  on the host main thread and does not return until the app terminates.
  The interpreter is suspended inside the host-call gate for that entire
  period. This is the correct topology — AppKit, WindowServer events,
  timers, and the GCD main queue all already assume this loop.
- **Guest `CFRunLoopRun` and guest `dispatch_main()` are not second
  loops to simulate.** They are translated into host loop operations on
  the same host loop (or, for `dispatch_main` in a non-GUI guest, into
  host `dispatch_main()`). A guest loop and a host loop draining the
  same sources would double-deliver events and starve the main queue.
- **The price of the native host loop is reverse callbacks.** Every
  delegate method, data-source query, timer firing, and main-queue block
  the host loop delivers is a guest function the host runtime must call.
  That is the IMP/block trampoline problem (sibling design): a native
  shim on the host side re-enters the interpreter, runs the guest IMP
  on the guest main stack, and returns a marshaled result. This doc
  fixes everything around that re-entry: thread identity, activation
  stack, ordering, nesting, termination, and the GCD side.

Assumptions grounded in the current code (`src/tl.c`, `src/host_call.s`):
arm64 guest interpreted by TL, host is x86_64 macOS, guest→host calls go
through the AAPCS64→SysV gate (`tl_host_call` / `tl_host_call_fp`),
`pthread_create` is intercepted 1:1 onto host pthreads
(`host_call_dispatch`, `guest_thread_entry`), and the guest `Cpu` is
`_Thread_local`. There is as yet no `objc_msgSend`, `CFRunLoop*`, or
`dispatch_*` interception — §§5–6, 10 say exactly where those land.

---

## 1. Three loops that must not be conflated

| Loop | Where it lives | Who drains it |
|---|---|---|
| **Host AppKit loop** | Host main thread, inside host `-[NSApplication run]` → `CFRunLoopRun` in `kCFRunLoopDefaultMode` (+ tracking/modal modes AppKit enters internally) | Host AppKit/CoreFoundation, natively. Feeds on the WindowServer event port, Mach ports, CF sources/timers/observers, and the libdispatch main-queue source. |
| **Guest CFRunLoop (intended)** | Guest code *believes* it owns a `CFRunLoopRef` per thread and calls `CFRunLoopRun` / `RunInMode` on it | Nobody — this loop **is** the host loop, viewed through proxied references (§5). Guest CoreFoundation code is not interpreted as a loop implementation. |
| **Guest GCD main queue** | Guest `dispatch_get_main_queue()` + `dispatch_async(main, block)`; in CLI guests, `dispatch_main()` | The host main queue, drained by whichever host loop is running on the main thread: host `[NSApp run]` for GUI guests, host `dispatch_main()` for CLI guests (§6). |

Two corollaries:

1. **The main queue is drained by a runloop, not by guest code.**
   `dispatch_async(dispatch_get_main_queue(), …)` from any guest thread
   runs its block only while the host main thread is inside a host loop
   (or host `dispatch_main()`). If guest main is blocked in
   `pthread_join`, `read()`, or a guest spin loop, main-queue blocks
   wait. That is faithful native behaviour; TL must not "help" by
   running main-queue blocks on a side thread.
2. **`dispatch_main()` and `[NSApp run]` are mutually exclusive ways to
   pump the main queue.** Native `dispatch_main()` services the main
   queue and dispatch sources directly and does not service AppKit's
   runloop sources (WindowServer port etc.). A guest may use one or
   the other as its top-level pump, never both (§6.1).

---

## 2. Chosen topology: the host loop is authoritative

```
guest main thread  ==  host main thread            (invariant, §3.1)
─────────────────────────────────────────────────────────────────
guest main ──objc_msgSend──▶ proxy ──gate──▶ host -[NSApplication run]
     ▲                                              │ CFRunLoopRun
     │  nested run_interp()                         ▼
     │  (IMP trampoline, §4)              host event dispatch:
     └──── guest delegate IMP ◀──── sendEvent: / timer / source
                  │                         main-queue proxy block
                  ▼
        guest code may call host APIs again (nested gate calls),
        stop the loop, post more work, or terminate the app.

guest worker threads == host pthreads (1:1, existing pthread_create shim)
     └── dispatch_async(main, blk) ──▶ host main queue ──(host loop)──▶
             proxy block ──▶ reverse trampoline ──▶ guest block invoke
```

Rejected alternatives, briefly:

- **Simulate the guest CFRunLoop in the interpreter** (guest
  CoreFoundation loop code interpreted, its `mach_msg`/`kevent` serviced
  by TL): rejected for GUI. The WindowServer port and `NSEvent` objects
  are host AppKit/CGS state; a simulated loop cannot receive them, and
  two loops would fight over the main queue. It also means interpreting
  dyld-cache CoreFoundation as a loop implementation — the largest
  possible surface for the least fidelity.
- **Broker process owning the host loop** (IPC per event, cf. agent-17
  §6.3): unnecessary on this host. The host is x86_64 and loads the
  x86_64 AppKit slice natively in-process; the loop can run in-process
  behind the gate. A broker remains the fallback only if in-process
  identity (bundle/TCC, sibling doc) proves unacceptable.

---

## 3. The `[NSApp run]` trampoline path, step by step

### 3.1 Preconditions (fail loudly, before entering the host loop)

1. **Guest main thread is the host main thread.** AppKit and the GCD
   main queue require the process main thread (`pthread_main_np()`).
   TL today interprets guest main on the host main thread; keep it that
   way forever. If any future refactor moves guest main to a spawned
   thread, GUI guests must be rejected at this check, not debugged
   inside AppKit. `[NSApp run]`, `NSApplicationMain`, `dispatch_main`,
   and `CFRunLoopRun` on the main-loop reference from a non-main host
   thread are hard traps with a named diagnostic (§9).
2. **A host `NSApplication` exists** (`sharedApplication` performed
   host-side by the ObjC/msgSend layer, sibling doc) configured from
   the guest bundle (activation policy, principal class) before the
   first guest window/menu call. The WindowServer connection
   (SkyLight/CGS) is established by host AppKit on first use on this
   thread — TL never opens it itself and never fakes a display.
3. **The guest delegate is wrapped.** `[app setDelegate:guestDelegate]`
   presents TL with a guest `id`. The host side must hold a host proxy
   object (§4) whose class pre-registers native IMP shims for every
   selector the guest delegate implements, *before* `finishLaunching`
   can be delivered. Identity rule: one guest `id` ↔ one host proxy,
   refcounts paired by the ObjC-proxy layer; the loop layer only relies
   on "the object AppKit calls is the proxy, the object guest code sees
   is the guest delegate."
4. **Loop-base guest stack pointer is recorded** in the main thread's
   context (`loop_base_sp = guest sp at the `[app run]` call site`).
   Asynchronous deliveries (main-queue blocks, wakeup sources) start
   their guest activation here; synchronous delegate callbacks start
   from the suspended frame's `sp` (§3.3). Conflating the two corrupts
   live guest frames.

### 3.2 Outbound: guest `main` → host loop

```
guest main:  [NSApp run]                     (or NSApplicationMain)
  → guest-runtime dispatch (sibling ObjC layer) resolves receiver proxy
  → outbound trampoline entry for -[NSApplication run]:
       marshal (none/one arg), assert main thread, record loop_base_sp,
       push activation frame (§3.3), call tl_host_call_gate(host_run)
host:        -[NSApplication run]
               → finishLaunching callbacks *before* first event:
                   applicationWillFinishLaunching:  ──▶ guest IMP (§4)
                   applicationDidFinishLaunching:   ──▶ guest IMP (§4)
               → CFRunLoopRun(default mode):
                   NSEvent from WindowServer ──▶ sendEvent:
                     ├─ action selectors / control targets ──▶ guest IMPs
                     ├─ delegate/data-source methods ──▶ guest IMPs
                     ├─ timers, CF sources, observers (host-registered
                     │    with native shims, §5) ──▶ guest callbacks
                     └─ dispatch main queue source ──▶ proxy blocks (§6)
               → returns only on [NSApp terminate:] / loop stop
  → gate returns; pop activation frame; guest pc := guest x30;
    guest main continues after [app run] (typically returns/exits).
```

While the host loop idles waiting for events, **no guest instructions
execute and `TL_MAX_STEPS` must not accrue** — the step budget (§10) is
charged only inside nested guest activations. An idle GUI app is not a
hung interpreter.

`NSApplicationMain(argc, argv)` as a guest import takes the same path:
the host function performs its own setup (application factory, launch
callbacks, then `[NSApp run]`) entirely host-side, except that every
callback into guest classes still crosses the IMP trampoline of §4.
The bundle/principal-class instantiation problem (host runtime cannot
instantiate an arm64 guest class) belongs to the ObjC/bundle sibling
docs; the loop-side requirement is only that callbacks may arrive
*synchronously during the outbound gate call*, including before the
first event — the activation machinery of §3.3 must already be armed.

### 3.3 Re-entry discipline: activation stack, sentinel, stacks

Today `run_interp()` loops over a single `_Thread_local Cpu`. The
moment a host→guest callback re-enters the interpreter while an outbound
gate call is suspended, that single register file is wrong: the suspended
guest frame's `x0–x30, sp, pc=x30, flags, v0–v31` must survive untouched
underneath the callback's frame. Therefore (prerequisite, §10):

- **Per-host-thread activation stack.** Outbound dispatch pushes a copy
  of the current `Cpu` (the "caller frame") and clears a fresh `Cpu` for
  the callback; callback exit pops and restores. The stack lives on the
  host heap per thread context, grows independently of both guest and
  host stacks, and is LIFO by construction (all crossings are
  synchronous).
- **Sentinel return address.** A callback activation is entered with an
  `x30` sentinel the dispatch loop checks before fetch — the same
  discipline as `guest_thread_entry`'s `x30 = 0` thread-exit sentinel,
  one level down; a guest tail-call (`b`/`ret` chains) landing on it is
  a return from the callback, handled identically. The sentinel *value*
  is the IMP-trampoline doc's (08) choice — it uses `x30 = 0` plus a
  status-returning `tl_run_guest` refactor, which is acceptable — but
  the loop layer's requirement is invariant: callback completion must
  be distinguishable by the trampoline from "guest main returned /
  process exit", and a nested activation ending must resume the
  suspended caller frame, never terminate the process.
- **Guest stack ownership.** A synchronous callback activation uses the
  suspended frame's `sp` (the guest stack at the outbound call site —
  there are no guest frames between, however deep AppKit's own stack is).
  Guest pushes grow down from there per AAPCS64; the 16-byte alignment
  at the callback entry mirrors a real `bl` from that call site.
  Asynchronous activations (main-queue blocks, §6) use `loop_base_sp`
  instead, because the suspended frame at delivery time may be an
  unrelated live callback. Activations on one guest stack are strictly
  LIFO: nested loop (`runModal`, `CFRunLoopRunInMode` inside a callback)
  returns before the outer callback resumes. Nothing may run a second
  guest activation on a stack whose frame is still live.
- **Guest thread identity is shared, register file is not.** The
  callback runs *as* the same guest thread: same guest TLS (`errno`,
  `pthread_self` proxy), same guest stack (§above), same signal mask.
  Only the `Cpu` register file is fresh. Guest TLS/`errno` writes inside
  a callback are therefore visible to the suspended guest caller — as in
  native code.
- **Depth and budget accounting are process-global.** Nested activations
  add host C frames (`run_interp` → gate frame → AppKit → shim →
  `run_interp` …). Cap activation depth (loud fatal past ~64) and charge
  every activation's instructions to one process-wide atomic step
  counter; a per-activation counter would let an event loop evade
  `TL_MAX_STEPS` forever. Also size the host main thread's stack for
  nesting (the process main thread cannot be resized after start —
  if AppKit nesting depth threatens it, guest main must be launched on
  a big-stack host thread that *is* `pthread_main_np` … which macOS
  forbids. Practical answer: keep guest main on the real main thread,
  keep shim/interpreter frames small, and treat depth-cap hits as
  diagnostics, per §9 — do not silently grow.)

---

## 4. Guest IMP callbacks: the loop's contract with the trampoline

The host loop only ever touches guest code through two reverse doors:
**IMP shims** (methods) and **block-invoke shims** (GCD/completion
blocks, §6). The ABI marshaling inside those shims (SysV register save,
type-encoding-driven AAPCS64 reconstruction, struct returns via `x8`,
selector interning) is the sibling IMP/block design. The loop imposes
these requirements on it:

1. **Pre-registration, not lazy discovery.** Host AppKit calls
   `respondsToSelector:` on the delegate proxy *before* invoking
   optional methods (`applicationShouldTerminate:`,
   `application:openFile:`, data-source methods, …). The proxy class
   must therefore carry a native shim for every selector the guest
   class implements, enumerated from the guest class's method lists at
   proxy creation (and updated if guest categories/`class_addMethod`
   later add selectors — invalidating the proxy class is the ObjC
   layer's job, but a stale `respondsToSelector:` returning NO for a
   method the guest just added breaks `finishLaunching` ordering, so
   the loop depends on it).
2. **SEL translation by name, cached both ways.** Host `SEL` ↔ guest
   `SEL` correspondence is by selector string. Guest-side `SEL` values
   the guest passes to host APIs (`performSelector:`, notifications,
   KVO key paths are strings) are interned in the guest runtime; host
   `SEL`s arriving at shims are interned host-side. Equality of `SEL`s
   is only ever tested within one runtime; the bridge must be a
   bijection per name.
3. **Marshaling follows the method type encoding.** The shim selects
   argument/return classes from `@encode` (integer, FP `v0–v7`, struct
   by value — `NSRect`/`CGSize` pairs in registers or on stack per
   Darwin rules, struct return through a guest-stack buffer referenced
   by `x8` with copy-back). Unknown/unsupported encodings fail loudly
   with selector + class + guest PC (§9) — a blind zero return is
   acceptable only for `void` methods, and even then the loop is
   poisoned (§4.6).
4. **Synchronous and LIFO, always on the loop thread.** A delegate
   callback never enqueues work for later and never runs on another
   thread: AppKit called it, on the main thread, mid-iteration, and the
   guest IMP returns a value AppKit consumes immediately. Two callbacks
   therefore never interleave; a callback that (transitively) calls
   `[NSApp run]`/`runModal` nests a new loop activation (§7.2) rather
   than reordering deliveries.
5. **Autorelease pools are per-activation on the guest side.** Host
   AppKit drains a host pool per loop iteration; a guest
   `@autoreleasepool` inside a callback is a guest-runtime pool drained
   at activation exit. Objects autoreleased by *host* code on behalf of
   guest receivers cross via the proxy layer; what the loop requires is
   only that pool drains which release the last reference to a proxy may
   synchronously run a guest `dealloc` IMP — i.e. pool drain is just
   another callback context (§3.1.4), not a special "safe to touch guest
   code" point guaranteed by AppKit. (Pool bridging details: ObjC
   sibling.)

### 4.6 Exceptions crossing the boundary

An ObjC exception thrown in guest code and caught by a guest `@try`
inside the same activation never reaches the loop. One that unwinds out
of the IMP (no guest handler) **cannot** propagate through host AppKit
frames — there is no shared unwind ABI across the gate, and `longjmp`
through host frames would corrupt AppKit state. Policy:

- The activation's landing pad (guest `setjmp` scratch, separate from
  host `siglongjmp` fault pads, cf. agent-09 §8) converts the unwind
  into a trampoline-local outcome: log selector, class, guest PC and
  exception name; return the zero value for the method's return class.
- Then disposition by callback kind:
  - **IMP/block activations whose result host code consumes** (delegate
    methods, data-source queries, completion handlers): **poison the
    loop** — request orderly termination (`[NSApp terminate:]` from the
    shim, host-side) so the app ends deterministically instead of
    continuing with a half-executed method and a fabricated zero.
  - **Void timer/observer/source callbacks** (agent-45's surface): no
    result is consumed, so follow 45 §6.5 — log, invalidate the timer/
    source, and let the loop continue. (Native propagates out of
    `CFRunLoopRun`; 45 flags this as a known divergence, adopted here.)
  Silent continuation after an IMP escape is the one unacceptable
  option; native behaviour in all cases is a crash with an exception
  report, and TL's divergence is a loud diagnostic instead.

`exit()`/`abort()`/`_exit()` from guest code at any depth simply end the
host process (guest `atexit` registry runs first, per the libc layer;
host `atexit` handlers registered by host AppKit also run — acceptable
and native-like). No attempt is made to unwind activations on process
exit.

---

## 5. Guest CFRunLoop API mapping

Guest imports of CoreFoundation runloop functions are intercepted like
`pthread_create` today — never passed blindly to the generic gate,
because `CFRunLoopRef`/`CFString**`/`CFAbsoluteTime` (double:
AAPCS64 `v0` vs SysV `xmm0`) and callback contexts all need translation.
Each guest logical loop maps to the host loop of the *host thread that
owns it*:

| Guest call | Host action | Rules |
|---|---|---|
| `CFRunLoopGetMain()` | Host `CFRunLoopGetMain()` | Returns the main-loop handle (§5.1). Legal from any thread (reference only). |
| `CFRunLoopGetCurrent()` | Host `CFRunLoopGetCurrent()` on the calling host thread | Guest worker thread ⇒ that host pthread's loop (created lazily by CF). Identity follows the 1:1 thread mapping. |
| `CFRunLoopRun()` | Host `CFRunLoopRun()` | Only on the owning thread: main loop only from guest main. **This is the nested-loop primitive** — see §7.2. |
| `CFRunLoopRunInMode(mode, sec, r)` | Host `CFRunLoopRunInMode(mode', sec, r)` | Mode translated by *string content* (§5.1); `sec` is `double` (FP args marshaled via the FP gate path). Return enum passes through. |
| `CFRunLoopStop(loop)`, `CFRunLoopWakeUp(loop)` | Host equivalents | Thread-safe in CF; callable from any guest thread on any loop handle. Stop affects the innermost running activation of that loop. |
| `CFRunLoopAddSource/Timer/Observer`, `Remove…` | Host equivalents on the translated loop | Callback contexts rebuilt host-side with native shims (§5.2). Adding to another thread's loop is legal; the callback fires on the loop's owning thread. |
| `CFRunLoopSourceInvalidate`, timer invalidate | Host equivalents, then retire registry entry | Refcounted against in-flight trampoline activations: a perform/callback already executing on the loop thread completes before the guest context is freed (§5.2). |
| `CFRunLoopGetMode` / mode enumeration | Host equivalents, mode strings copied back as guest strings | Only as much fidelity as host provides; do not invent guest mode objects. |

### 5.1 Handles and modes

- **Loop references are opaque** (`CFRunLoopRef`): guest code must never
  dereference one (`struct __CFRunLoop` internals are not guest ABI),
  and guest code must never receive a raw host `CFRunLoopRef` — per
  agent-45 §4, the guest-visible handle is a TL-minted record id for
  every CF object crossing here (runloops, timers, observers, sources).
  TL validates every handle against its registry (guest-handle ↔ host
  ref, owning host thread) on entry and traps on a value it did not
  mint. Equality preservation is required (same loop ⇒ same guest
  handle value, so guest dictionary keys and `==` work), as is balanced
  retain/release.
- **Modes are strings.** `kCFRunLoopDefaultMode`, `NSDefaultRunLoopMode`,
  `NSEventTrackingRunLoopMode`, `NSModalPanelRunLoopMode` are guest
  `CFString`s; translate by content to a cached host `CFString` (common
  modes pre-seeded). Custom guest mode names mint a host mode of the
  same content. Passing a mode pointer TL cannot read as a guest string
  is a loud trap (§9), never a blind pointer pass. Common-mode
  membership (which modes `kCFRunLoopCommonModes` expands to) is
  host-defined and inherited as-is — this is precisely what a simulated
  loop would get wrong during mouse tracking or modal panels (§7.3).

### 5.2 Sources, timers, observers: context shims

A guest `CFRunLoopSourceContext` contains guest function pointers
(`schedule`, `perform`, `cancel`, …) and a guest `info` pointer. Host CF
will call those through function pointers it owns, so TL mints a host
context: native shim functions with `info` = a registry handle carrying
{guest context address, guest fn pointers, owning guest thread}, and
copies the scalar fields (`version`, `retain`/`release` shims that
adjust the guest-object refcount via the proxy layer, `copyDescription`,
`equal`/`hash` by guest `info` identity). Each native shim enters the
interpreter exactly like an IMP callback (§4): fresh activation on the
loop thread, `x0 = guest info`, arguments per the CF callback prototype,
guest stack per §3.3 (synchronous from the loop's current activation).

Timers need `CFAbsoluteTime` handling (double in/out, `CFAbsoluteTimeGetCurrent`
via the FP gate) and the fire-order guarantee is host CF's (by fire
date, then registration order) — TL registers nothing extra and polls
nothing.

Registry lifetime: the entry is freed only when (a) the host source/timer
is invalidated/removed **and** (b) no trampoline activation for it is in
flight. Invalidation from another guest thread while the loop thread is
mid-callback is the classic race; the activation refcount (§3.3 stack)
is the synchronisation point — invalidate marks, the shim's exit path
retires.

---

## 6. Guest GCD: main queue, `dispatch_main`, workers

Guest `dispatch_*` is intercepted as a surface (host libdispatch called
natively on translated queue/object handles), exactly as
`pthread_create` is today. Blocks are the hard part and are owned by the
block-trampoline sibling; this section fixes queue topology and ordering.

### 6.1 Two guest personalities, one topology decision each

| Guest top-level pump | Translation | Never |
|---|---|---|
| GUI: `NSApplicationMain` / `[NSApp run]` | Host `[NSApp run]` (§3). `dispatch_get_main_queue()` returns the host main queue; main-queue blocks drain inside the host runloop (common modes). | Guest `dispatch_main()` after/around `[NSApp run]` — trap if called on the main thread while the host loop owns it. |
| CLI: `dispatch_main()` (never returns) | Host `dispatch_main()` on the (guest-main) host main thread. Guest main-queue blocks run via proxy-block trampolines; dispatch sources/timers are serviced by host libdispatch directly. | Entering host `[NSApp run]` "to pump the main queue" — AppKit sources would then also be serviced, changing semantics, and CGS would be opened by a console guest. |

Decision point is the first of the two calls on guest main; the other
becomes a loud trap (§9) rather than a second pump. A guest that does
neither (pure `pthread_join` main) simply gets no main-queue or timer
delivery until it starts a loop — faithful starvation, including the
classic bug where `dispatch_async(main, …)` from main before
`dispatch_main()` *does* run (queued, then drained by the pump).

### 6.2 Queue mapping and the main queue

- `dispatch_get_main_queue()` → host main queue (singleton handle;
  pass-through by registry identity, §5.1 rules). `dispatch_get_global_queue`,
  guest-created serial/concurrent queues → host queues of the matching
  class and translated QoS (QoS fidelity is the GCD sibling's table;
  ordering, §7, does not depend on QoS).
- `dispatch_async(main, guestBlock)` from **any** guest thread →
  host `dispatch_async(hostMainQueue, proxyBlock)`. Thread-safe, FIFO
  per queue. The proxy block's invoke is a native shim that re-enters
  the interpreter on the main thread (§6.3) — AppKit never sees a guest
  block pointer.
- `dispatch_sync(main, block)` from a **worker** guest thread → host
  `dispatch_sync`. The worker's host thread blocks in libdispatch until
  the main loop runs the proxy block. Deadlock cycles through guest
  `pthread_join(main)` are possible exactly as natively (no detector in
  v1; §12). From guest **main itself**, `dispatch_sync(main, …)` is a
  guaranteed self-deadlock: pre-detect (caller activation is a
  main-thread activation — actually executes on main — with target =
  main queue) and fail with a named diagnostic instead of hanging
  inside host libdispatch (§9). Detecting "actually executes on main"
  is reliable here because guest main == host main (§3.1.1) — no
  queue-label heuristics needed.
- `dispatch_after`, timers, semaphores, groups, barriers, `dispatch_apply`,
  dispatch sources: host-native on translated handles. `dispatch_time`
  values computed host-side by the intercepted call pass through as
  opaque `uint64_t`s (host `dispatch_time_t` bits) — guest arithmetic on
  them goes through intercepted calls, never raw constants, which is
  already the GCD contract. `dispatch_source` cancel/event handlers are
  guest blocks → proxy blocks (§6.3); sources register their target
  queue host-side, so a source targeted at the main queue delivers on
  the loop thread like any main-queue block.

### 6.3 Block execution contexts (the worker-pool problem)

A guest block invoked by host libdispatch runs on a *host* thread that
may be a libdispatch worker, reused across unrelated blocks. The
interpreter needs, per such host thread, a stable guest thread context
(cached `Cpu` activation arena, guest stack, guest TLS block) created
lazily on first block entry and reused for every block that host thread
ever runs — matching native reality (dispatch workers are real pthreads
with persistent TLS), and giving `pthread_self()` inside a block a
stable, distinct guest identity per worker. Rules:

- **Pool contexts are not guest pthreads created by the guest.** They
  must not be joinable/detachable targets, must not appear in
  guest-visible thread enumerations beyond `pthread_self()`, and die
  with the host worker thread. Guest code that stores a block's
  `pthread_self()` and later messages/joins it is outside the model —
  trap on `pthread_join` of a pool identity rather than corrupting the
  pool.
- **Main-queue blocks use the guest main context**, with activations
  rooted at `loop_base_sp` (§3.1.4) — never at the `sp` of a callback
  that happens to be suspended when the host loop drains the queue.
- **Serial-queue guarantee is inherited, not re-implemented.** A guest
  serial queue maps to one host serial queue; blocks run one at a time
  (on possibly different pool threads, hence different guest stacks —
  native-identical). TL adds no ordering of its own on top of host
  queue semantics, which is the entire point: §7's invariants are
  host invariants.
- **Block lifetime is paired.** Host proxy blocks are copied/retained by
  libdispatch; guest blocks are `Block_copy`/`Block_release`d by guest
  code. The block sibling owns the pairing (one proxy per guest block,
  dispose routed to the guest block's dispose helper through the
  trampoline). Loop-side requirement: a proxy block must never invoke
  after its guest block is freed, and libdispatch releasing its last
  reference may synchronously run guest dispose helpers — another
  callback context, entered with the ambient activation rules (§3.3)
  of whatever thread drops the reference.

### 6.4 Guest threads that run their own loops

A guest-created thread (`pthread_create` shim, 1:1 host pthread) that
calls `CFRunLoopRun` runs the host loop of its own host thread (§5).
Hosting the loop natively there is correct and needed: `NSTimer`s,
`CF` sources, and runloop-mode timers on that thread fire on that
thread, and `CFRunLoopStop`/`WakeUp` from main reach it thread-safely.
Two traps: (a) such a loop must never be asked to run the *main* loop
reference (§5 table) — `CFRunLoopRunForMain` from a worker is a §9 trap;
(b) AppKit objects (views, windows) touched from that thread remain
AppKit-thread violations exactly as natively — host AppKit asserts;
TL does not add a friendlier confinement layer in v1.

`performSelectorOnMainThread:` / `performSelector:onThread:` from guest
code: route through the host ObjC implementation on the proxy receiver
(host performs it, delivering to the guest IMP via §4), *not* through a
TL-invented queue hop. `waitUntilDone:YES` then blocks the calling guest
thread in host code until the main loop delivers — faithful, including
deadlock-symmetric-with-`pthread_join` behaviour.

---

## 7. Ordering guarantees

These are the invariants the whole design exists to preserve. All are
host-CF/libdispatch invariants inherited by running the host loop
natively; TL's obligation is to add no extra pumps, threads, or polls
that could reorder them.

- **I1 — Single serialisation point for main-thread work.** Events,
  delegate callbacks, timers, sources, observers, and main-queue blocks
  delivered to guest main all execute on the host main thread, one at a
  time, in host loop order. Guest code therefore sees the same
  "main thread is never concurrent with itself" contract as native.
- **I2 — Loop iteration order is host order.** Within an iteration:
  observers (`BeforeTimers`/`BeforeSources`/`BeforeWaiting`…), due
  timers/sources, event dispatch, main-queue drain, observers
  (`AfterWaiting`/`Exit`) — as host CF sequences them, registered
  callbacks shimmed in place. TL never drains the main queue from a
  second site (e.g. an interpreter step hook) to "be helpful"; that
  would reorder blocks relative to timers and events.
- **I3 — Per-queue FIFO (serial) and barrier semantics are host
  libdispatch semantics on the translated queue.** FIFO applies to
  enqueue order from any set of guest threads; cross-queue order is
  unspecified, as natively.
- **I4 — Nested loops are LIFO activations.** `runModal`,
  `CFRunLoopRunInMode` inside a callback, or a guest `CFRunLoopRun` in a
  main-queue block push a nested host-loop activation on the same
  thread. `CFRunLoopStop` stops the innermost activation of that loop;
  events/timers for the outer activation are not lost — host CF
  re-enters the outer `CFRunLoopRun` frame after the inner returns.
  Activation depth is capped (§3.3); each level costs interpreter+gate
  host frames, so the cap is a stack-safety bound, not a semantic one.
- **I5 — Mode behaviour is host behaviour.** During AppKit event
  tracking, the host loop runs in tracking/common modes: main-queue
  blocks and common-mode timers continue (or not) exactly as host CF
  decides. TL must register guest timers/blocks with the mode sets the
  guest asked for and nothing wider ("add to common modes" is a guest
  API choice, not a TL default).
- **I6 — Cross-thread wakeup is prompt and unordered-by-design.**
  `CFRunLoopWakeUp`, `dispatch_async(main,…)`, source signalling from
  workers wake the host loop via the host mechanisms; TL adds no
  polling interval. Relative order of two wakeups enqueued concurrently
  from two workers is unspecified, as natively.
- **I7 — Guest secondary-thread code is truly concurrent.** Worker
  guest threads execute guest instructions on their host pthreads
  simultaneously with the suspended main activation; shared guest memory
  synchronisation is guest atomics/locks bottoming out in host futex —
  poisoned or reordered by nothing in the loop layer. The one global
  caveat inherited from today: interpreter shared structures (region
  registry, import table) must stay thread-safe under the §3.3
  activation model; the loop adds nested re-entry on the main thread
  but no new sharing.
- **I8 — Async signals deliver at loop points, never mid-callback.**
  A host signal arriving while the main thread is inside the host loop
  or a guest activation cannot run a guest handler in signal context.
  The host handler (async-signal-safe, sets a flag/enqueues) defers to
  the next loop iteration boundary (a CFMachPort/source TL installs on
  the main loop, or the main-queue drain point) where the guest handler
  runs as an ordinary activation. Synchronous faults keep the existing
  fault-handler/landing-pad path (agent-09 §7) — including the rule
  that a fault inside a nested activation reports that activation's
  guest PC, which the activation stack (§3.3) now makes well-defined.

---

## 8. Termination and exit paths

| Path | Effect in this design |
|---|---|
| Guest calls `[NSApp terminate:]` (typically from a delegate IMP or menu action) | Host AppKit posts termination; delegate `applicationShouldTerminate:` shim runs first (may veto — host honours the veto, loop continues; TL adds nothing). On acceptance: `applicationWillTerminate:` shim, host loop returns, `[app run]` gate returns, guest main resumes after the call and exits normally. Exit code is guest main's. |
| Guest calls `CFRunLoopStop(mainLoop)` from a callback with no `[NSApp run]` active (CLI-style loop, §6.1) | Innermost host `CFRunLoopRun` returns `kCFRunLoopRunStopped`; guest code after its `CFRunLoopRun` call continues in the interpreter. |
| `dispatch_main()` guest calls `exit()` from a main-queue block | Host process exits inside the block's activation (§4.6); no unwinding attempted. |
| Uncaught guest exception escapes an IMP/block activation | Shim logs, returns zero, poisons loop → orderly host termination (§4.6). Diagnostic names selector/block, guest PC, exception. |
| Host loop idle forever (GUI app never terminated; CLI `dispatch_main` with no sources) | Process waits in host loop, zero guest instructions, zero step-budget charge (§3.2). Timeout/kill is the harness's decision, not TL's. |
| Guest main returns without ever entering a loop | `run_interp` ends at the `pc==0`/sentinel condition as today; process exits with guest status. Any still-pending main-queue blocks are dropped (native: same). |

---

## 9. Failure modes (loud, named, never silent half-pumps)

| Condition | Behaviour |
|---|---|
| `[NSApp run]` / `NSApplicationMain` / `dispatch_main` / running the main loop, off host main thread | Fatal diagnostic `eventloop: <api> requires main thread (guest tid … on host …)`, exit ≠ 0. |
| Second top-level pump (`dispatch_main` in a guest already in `[NSApp run]`, or vice versa) | Fatal diagnostic naming the first pump. No nested second pump is ever entered. |
| `dispatch_sync(main, …)` from guest main | Fatal diagnostic (would self-deadlock in host libdispatch). From workers: allowed (§6.2). |
| Runloop handle / mode string / source context TL did not mint or cannot parse | Fatal diagnostic with the guest API name and offending value. Never blind-passed to host CF. |
| Callback activation depth > cap, or host stack watermark | Fatal diagnostic (`eventloop: callback nesting …`) with the activation chain (selectors/selectors+PCs). |
| IMP/block shim encounters unknown type encoding | Log selector + class + guest PC; `void` → return and poison loop (§4.6); non-void → fatal. Never fabricate a plausible return. |
| Guest exception escapes activation | §4.6 policy. |
| `pthread_join`/`detach` naming a GCD pool identity (§6.3) | Fatal diagnostic; pool identities are not guest threads. |
| Host loop exits unexpectedly with guest main still expecting events (e.g. window server connection lost) | Diagnostic + nonzero exit; TL does not restart the host loop behind guest code's back. |

---

## 10. Implementation hooks in the current code

All of this lands at existing seams; no new architecture is needed
beyond the activation stack:

1. **`host_call_dispatch()` special-case table** (today: `pthread_create`,
   `pthread_self`, …) gains, before the generic SysV fall-through:
   `objc_msgSend` family (with the ObjC sibling), `NSApplicationMain`,
   `-[NSApplication run]`/`terminate:` entry points as intercepted
   sends, the §5 `CFRunLoop*` set, and the §6 `dispatch_*` set
   (`dispatch_main`, `dispatch_async/sync/after`, `dispatch_get_main_queue`,
   queue/source/semaphore constructors). The generic gate must never see
   a runloop/block/queue handle — interception is all-or-nothing per
   symbol family, as with `pthread_create` today.
2. **Activation stack** (§3.3): replace the implicit single-`Cpu`
   assumption in `run_interp`/dispatch with push-on-outbound /
   push-on-reverse-entry / pop-on-return. `guest_thread_entry`'s fresh-`Cpu`
   setup becomes the "new thread" case of pushing a root activation
   (its `x30=0` sentinel stays the thread-exit case; callbacks use the
   distinct return sentinel).
3. **Reverse gate assembly** (new, sibling-owned): a SysV-side entry that
   saves the full host register/FP context AppKit/libdispatch called
   with, so the IMP/block shim can rebuild AAPCS64 guest state. The
   outbound `tl_host_call` gate is not reusable in reverse.
4. **Loop registries** (host-side tables, mutex-guarded): runloop handles
   (guest handle ↔ host ref ↔ owning thread), mode strings (content →
   host `CFString`), source/timer/observer contexts (§5.2), queue
   handles, block proxies (sibling-owned, referenced here). All lookups
   on the dispatch path; resolution/mutation only during load or under
   the registry lock, never held across a host call (same rule as the
   trampoline table lock).
5. **Global step budget**: convert `TL_MAX_STEPS` accounting to a
   process-wide atomic charged by every activation (§3.3); idle host-loop
   time charges nothing.
6. **Tracing**: `TL_TRACE_EVENTS=1` (new env, sibling CLI doc to ratify)
   logging, with a global sequence number: loop entry/exit (depth, mode),
   each reverse callback (kind, selector/block id, guest IMP PC, thread),
   `CFRunLoopStop`/`WakeUp` translations, main-queue enqueue/deliver
   counts, termination. Ordering bugs are invisible without a total
   order log; fixtures (§11) diff these logs.

---

## 11. Test fixtures

1. **Minimal GUI lifecycle**: window + button; assert order:
   `willFinishLaunching → didFinishLaunching → action: → shouldTerminate:
   → willTerminate`, then host loop returns and guest main exits 0.
   Negative control: terminate vetoed once (`applicationShouldTerminate:`
   returns NO) — loop must continue.
2. **Main-queue ordering**: 4 guest workers each `dispatch_async(main)`
   2,500 blocks before `finishLaunching` completes; assert per-queue
   FIFO, total order consistent with a single sequence log, no block
   runs on a non-main thread (`pthread_self` check inside block).
3. **`dispatch_sync(main)` from worker** returns block's result;
   from main → §9 diagnostic within timeout (must not hang).
4. **Nested loop**: delegate callback enters `CFRunLoopRunInMode`
   (tracking-style custom mode) with a timer that stops it; assert the
   outer callback resumes after, timer order preserved, depth log LIFO.
   Modal-panel variant (`runModalForWindow:`) if panel support lands.
5. **Secondary-thread loop**: guest worker runs its own `CFRunLoopRun`
   with a repeating timer; main stops it via `CFRunLoopStop` from
   another thread; assert firing count ≥2 and clean thread exit.
   Worker attempting to run the main loop → §9 trap.
6. **CLI personality**: non-GUI guest: `dispatch_async(main)` ×3 then
   `dispatch_main()`; blocks run in order on main; `exit` from third
   block ends process with expected code. Same guest calling `[NSApp run]`
   after `dispatch_main` setup → trap.
7. **Exception boundary**: delegate throws uncaught in
   `applicationDidFinishLaunching:` → diagnostic names selector + guest
   PC, process terminates (nonzero/logged), no hang. Caught-inside-guest
   variant: exception handled by guest `@try` in the IMP, loop unaffected.
8. **Idle loop**: GUI fixture launched, no events: `TL_MAX_STEPS` budget
   not consumed while idle; synthetic event after a delay still delivered.

---

## 12. Dependencies and open questions

Owned by sibling agents-app docs, depended on here: **IMP trampoline**
(doc 08 — reverse ABI, activation entry, §4 details; its `x30=0` +
status-loop form is the accepted implementation of §3.3), **runloop
timers/observers** (doc 45 — records, guest handles, §4.6 timer callback
disposition, nested-run plumbing), **autorelease pools** (doc 12),
**selectors** (doc 11), **ObjC proxies** (delegate
wrap, `respondsToSelector:` pre-registration, SEL bijection, pool
bridging), **blocks/GCD proxies** (capture translation, proxy lifetime),
**pointer/CF bridging** (handle representation, strides for struct-by-value
delegate args), **threads** (pool-context creation, TLS for dispatch
workers, wait-for cycle detection if §6.2 deadlocks ever need more than
a diagnostic), **bundle/`NSApplicationMain`** (principal class, activation
policy, identity presented to WindowServer/TCC).

Open questions for the integrator:

1. Depth cap and host main-thread stack budget under AppKit nesting
   (§3.3): measure with the §11.4 fixture before fixing numbers.
2. `dispatch_sync`-to-main deadlock cycles through guest `pthread_join`:
   v1 accepts faithful deadlock; a wait-for-graph detector is a
   follow-up only if field reports demand it.
3. Headless test guests (no display/WindowServer) still need the host
   loop: CI fixtures in §11 must either run under a window server or
   use the CLI personality — decide with the bundle doc which guests
   qualify for which.
4. Signal delivery point (§7 I8): a TL-owned CFMachPort source on the
   main loop vs. main-queue drain hook — pick whichever the host CF
   version services in *all* modes including tracking, and record the
   choice here when made.
