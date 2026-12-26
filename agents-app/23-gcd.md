# 23 — GCD/libdispatch: `dispatch_main`, the main queue, pumping, and `dispatch_after`

**Verdict up front:**

- **Do not forward guest `dispatch_*` calls generically to host libdispatch.**
  Scalar queue APIs (`dispatch_get_main_queue`, `dispatch_time`, …) forward
  safely, but every block-taking API (`dispatch_async`, `dispatch_after`,
  `dispatch_once`, groups, sources, …) is currently a crash waiting to happen:
  host libdispatch will `_Block_copy` and later `invoke` an **arm64 guest
  block** from x86_64 code (§2).
- **The main queue is not a queue that runs by itself.** It runs only when
  the *guest main thread* is "pumping": inside host `dispatch_main()`, inside
  a host/guest `CFRunLoopRun`, or inside a `tl`-emulated pump loop standing
  in for one of those. A guest main thread that is interpreting straight-line
  code, busy-looping, or blocked in `read()`/`pthread_join()` executes **no**
  main-queue blocks and **no** `dispatch_after(..., main_queue, ...)` timers,
  however overdue they are (§3). This is native semantics, not a `tl` bug.
- **`dispatch_main()` never returns**, so it cannot be serviced by the
  current `host_call_dispatch()` shape (call host fn, write `x0`, set
  `pc = LR`). It needs a dedicated interception that takes over the main
  thread permanently (§4.4).
- **Recommended split:** host libdispatch (real x86_64, already in-process)
  owns global/custom queues and worker-side timers, behind **block proxies**
  (§4.2–4.3). For GUI guests this note agrees with `19-eventloop.md` §6:
  the main queue is the **host singleton**, pumped by the host
  `[NSApp run]`/`CFRunLoop` (GUI) or host `dispatch_main()` (CLI), reached
  through the same proxies (§4.5 mode B). A **`tl`-owned** main queue
  (sentinel handle, mode A) is retained only as the *pre-broker interim*
  for headless CLI fixtures, where no host loop exists yet and the
  queue must be testable; it is retired, not mixed, the moment a host
  pump is present (§4.5). Proxy machinery is identical either way.
- **`dispatch_after` deadlines are floors, not appointments.** Host (and
  `tl`) timers may fire late (coalescing, pool saturation, unpumped main
  thread, system sleep); they must never fire early. `dispatch_after` to
  the main queue whose deadline passes while main is not pumping fires at
  the *next pump*, in deadline order (§5).

This note supersedes `agents/09-threads-signals.md` §9 for the actual
product. 09 deferred GCD because it was written for a hypothetical
x86_64-Linux guest whose concurrency is pthreads/futexes. Amdora's real
guest is arm64 **Darwin** Mach-O (`README.md` §What works), so GCD is not
optional surface — every nontrivial Darwin GUI and most Foundation CLI
binaries use it — and §9's "guest import of `dispatch_*` fails loudly" is
only acceptable as the *interim* behaviour (§6 phase 0), not the design.

**Grounding in current code** (all `src/tl.c`): imports resolve by
`dlsym` against host `/usr/lib/libSystem.B.dylib` (l.104–120); intercepted
imports are special-cased in `host_call_dispatch()` (l.535, today
`pthread_create/join/detach/self/equal/exit`, `dlsym`); guest memory is
host VAs at a slide (`map_guest`, l.393–415) in the **same process** as
the host, so host pointers returned to guest code are usable verbatim;
guest thread state is a `_Thread_local Cpu cpu` (l.131) driven by
`run_interp()` (l.629) with no pump hooks; secondary guest threads are
host pthreads running `guest_thread_entry()` (l.1504) on a fresh 8 MiB
guest stack with `LR = 0` as the exit sentinel. `README.md` l.48 lists
"GCD/libdispatch blocks" as not yet supported. Every design point below
is phrased against those facts.

---

## 1. Host libdispatch behaviour (the contract `tl` inherits)

`tl` runs in the host process, so host libdispatch is real x86_64
libdispatch in the shared cache. Its *documented* contract — the only
part `tl` may rely on — is:

### 1.1 Queues in general

- `dispatch_get_global_queue(qos_class, flags)` returns a process-wide
  concurrent queue; blocks run **concurrently on libdispatch worker
  threads**, in no order. `dispatch_queue_create(label, attr)` creates a
  serial (default) or concurrent (`DISPATCH_QUEUE_CONCURRENT`) queue;
  serial queues guarantee FIFO order and mutual exclusion of their blocks.
- `dispatch_async(queue, block)` retains the queue, **copies the block**
  (stack → heap copy if needed, running the block's copy helper), enqueues,
  and returns immediately. `dispatch_sync` does the same but blocks the
  caller until the block finishes; the enqueue/dequeue pair is a
  synchronisation point (happens-before between block completion and
  `dispatch_sync` return). `dispatch_async_f(queue, ctx, fn)` /
  `dispatch_sync_f` take a plain C function pointer instead of a block.
- `dispatch_once(pred, block)` runs the block exactly once process-wide
  per `pred` (zero-initialised `long` token in caller memory; host performs
  atomic test-and-set on it). `dispatch_once_f` is the `fn(ctx)` variant.
- Queue objects are opaque `dispatch_object_t` pointers, reference
  counted (`dispatch_retain`/`dispatch_release`, macros/symbols depending
  on OS/object-retain mode). **Passing a queue pointer means nothing to
  guest code except that it round-trips back into `dispatch_*` calls** —
  important for §2, because it means host queue pointers can be handed to
  guest code verbatim in this same-address-space design.

### 1.2 The main queue

- `dispatch_get_main_queue()` returns a singleton **serial** queue. Its
  blocks execute **only on the process main thread** (`pthread_main_np()`
  true), never concurrently with each other, in FIFO enqueue order. A main
  block that `dispatch_async`s another main block appends it; it does not
  run inline. §1.2's guarantees end there: no latency bound, no fairness
  versus runloop timers/sources beyond host implementation detail.
- `dispatch_async(main, …)` from **any** thread (main included) only
  enqueues and wakes the main thread *if it is currently servicing the
  queue* (§1.3). From a background thread this is the standard
  "hop to the UI thread" idiom; from the main thread during setup it
  defers work to "whenever the app starts pumping", which may be after
  `main()`'s own later code has run — reordering surprises here are
  application bugs, not runtime bugs.
- `dispatch_sync(main, …)` from a non-main thread blocks that thread until
  main executes the block — which requires main to be pumping (§3). From
  the main thread itself it can never complete: libdispatch diagnoses the
  self-sync (current-queue tracking) and aborts rather than executing
  inline or hanging. `tl` replicates the diagnosis (§4.6); it must never
  special-case "just run it now", which would break FIFO/serial semantics
  for blocks already queued ahead of it.
- There is **no drain on exit**: returning from `main()` or calling
  `exit()` discards pending main-queue blocks and pending timers. Blocks
  enqueued from `atexit` handlers likewise never run unless a pump is
  active during teardown — which, natively, it is not.

### 1.3 Who services the main queue: `dispatch_main()` vs `CFRunLoop`

Natively there are exactly two pump owners, and they are mutually
exclusive in practice:

1. **`dispatch_main()`** — the caller (main thread, typically `main()`
   itself) hands the thread to libdispatch permanently. libdispatch blocks
   the thread on a private Mach port/timer wakeup, executes main-queue
   blocks as they arrive (and `dispatch_after` timers targeted at the main
   queue when they expire), and **never returns**. No runloop sources are
   touched: there is no WindowServer event source, no `CFRunLoopTimer`,
   no AppKit. This is the pump for queue-only CLI tools and for
   non-Darwin/libdispatch-standalone programs.
2. **`CFRunLoopRun()`** (what `NSApplicationMain`/`UIApplicationMain` spin
   up) — CoreFoundation registers a runloop source backed by the dispatch
   main-queue port. Each runloop iteration that finds the source signalled
   drains main-queue work on the main thread *between* event/timer
   sources. Enqueueing to the main queue signals that port, which wakes a
   runloop blocked in `CFRunLoopRunInMode` even with no other source
   activity. `dispatch_main()` must not also be running — two loops cannot
   both own the main thread, and in practice the second call is unreachable
   code after the first.

GUI apps overwhelmingly use (2): AppKit never calls `dispatch_main()`. A
guest GUI binary that calls `dispatch_main()` before `NSApplicationMain`
has, by definition, declined to show windows — its main blocks run, its
event sources do not. `tl` should say so (§3.3) rather than silently
accepting the call.

> Private names (`_dispatch_main_queue_service_4cf`, the main-queue Mach
> port accessors, timer-wheel internals) exist in various libdispatch/CF
> builds but are **not** API. `tl` must depend only on the contract above
> plus empirical checks on the target macOS (§7), never on private symbol
> presence. The one exception: if `tl` forwards queue work to host
> libdispatch (§4), it needs no private symbols at all — the public
> `dispatch_async(dispatch_get_main_queue(), proxy)` wakes the host pump
> by itself.

### 1.4 `dispatch_after` and timers (host behaviour)

- `dispatch_time(now, delta_ns)` returns an uptime-clock timestamp
  (`DISPATCH_TIME_NOW` = 0 baselines at "now"; adding a signed ns delta;
  overflow/less-than-now values are in the past). `dispatch_walltime(tp)`
  returns a wall-clock timestamp (high-bit-tagged epoch) for the timer
  APIs that accept it. `dispatch_after(when, queue, block)` arms a
  one-shot internal timer: the (copied) block is enqueued to `queue` at or
  after `when`, subject to that queue's own rules — i.e. **timer expiry
  enqueues; the queue decides when it runs**. For the main queue those are
  two separate delays (§5.1).
- Host timers are **coalesced**: libdispatch may delay a timer within a
  tolerance window (growing with the delay/QoS) to batch wakeups. A timer
  armed for +10 ms firing at +40 ms under load is conforming behaviour.
  Conversely a timer must never fire *before* its deadline — except that
  `dispatch_time(NOW, negative)` / overflowed deadlines are already past
  and fire as soon as the target queue runs them ("as soon as" still
  meaning "next pump" for the main queue).
- Uptime vs wall clock: `DISPATCH_TIME_NOW`-based delays are monotonic
  (immune to clock changes). Walltime-based timers follow `CLOCK_REALTIME`
  and can fire drastically early/late across a clock step. System sleep
  suspends timers either way; on wake, overdue timers enqueue in order.
- `dispatch_after` has **no cancel handle** (the block runs, unconditionally,
  when queued — cancellation patterns use `dispatch_block_cancel` with
  `dispatch_block_create`, or check a flag). The repeating-timer API is
  `dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER)` +
  `dispatch_source_set_timer` + an event handler block, normally targeted
  at a queue with `dispatch_set_target_queue`; §6 tiers it as a follow-on,
  not part of the `dispatch_after` path.

---

## 2. Why naive forwarding fails in `tl` today

A guest arm64 block literal is a struct **in guest memory**:

```
offset 0   isa        -> _NSConcreteStackBlock / _NSConcreteGlobalBlock / _NSConcreteMallocBlock
offset 8   flags      (HAS_COPY_DISPOSE, heap, is_global, …)
offset 16  reserved
offset 24  invoke      -> guest arm64 code address
offset 32  descriptor  -> { reserved, size, copy_helper?, dispose_helper? }
offset 40  captures…   (by-value copies, __block boxes, retained objects)
```

Host libdispatch, handed this pointer by the generic host-call path,
will (a) `_Block_copy` it at enqueue time — reading `flags`/descriptor
and, if `HAS_COPY_DISPOSE` is set (any capture needing copy semantics:
`__block` variables, ObjC objects, nested blocks), **calling the guest
arm64 copy helper as if it were x86_64 code**; and (b) later call
`invoke` on some worker thread, again executing arm64 bytes natively.
The interpreter never gets control: the first symptom on x86_64 is a
wild jump into guest `__TEXT` bytes decoded at the wrong width, i.e. a
host crash with no guest PC. The same hazard applies to any *other* host
API that copies/invokes blocks (Foundation completion handlers, sorting
with comparators, `dispatch_apply`, …) — GCD is just the most common.

Three further mismatches, even if (a)/(b) were fixed by magic:

- **`dispatch_main()` cannot return.** `host_call_dispatch()`'s contract
  is "call `fn`, store `x0`, `pc = x30`". Calling host `dispatch_main()`
  through it never comes back — process-lifetime control transfer hidden
  inside a shim that looks like an ordinary call. It must be intercepted
  by name, before the generic path (§4.4).
- **Execution thread ≠ guest thread identity.** Host worker threads are
  libdispatch's pool, not `guest_thread_entry` threads. Inside a block,
  guest `pthread_self()` (today: straight host `pthread_self()`, l.573)
  would return the pool thread, `cpu` TLS would be whatever that thread
  last ran, and successive blocks reusing the thread would inherit stale
  guest registers/errno/TSan state. Block entry must therefore be a
  *managed* interpreter entry (§4.3) that resets/registers guest state,
  exactly as `guest_thread_entry` does for `pthread_create`.
- **Stack lifetime.** A stack block's captures live in the *caller's*
  guest frame, which returns before an async block runs. Native
  `dispatch_async` copies at enqueue; `tl`'s proxy must snapshot captures
  at enqueue too (§4.2), not reference the original block address and
  hope. (Global blocks — no captures, `isa = _NSConcreteGlobalBlock` —
  and already-heap blocks retained by `_Block_copy` are the easy cases.)

What *does* forward safely today, unchanged: everything with no block
and no guest function pointer — `dispatch_get_main_queue`,
`dispatch_get_global_queue`, `dispatch_queue_create` (label/attr are
host-readable guest pointers and bitmask constants), non-block
`dispatch_queue_*` getters, `dispatch_time`/`dispatch_walltime`,
`dispatch_retain`/`release`, `dispatch_once`'s token pointer (but not its
block), `dispatch_set_target_queue`. §6's table tiers every entry point.
Phase 0 (§6) must nonetheless *block* the block-taking symbols loudly
rather than letting the generic path reach them.

---

## 3. Guest main-thread pumping: the central concept

### 3.1 Definition and state machine

`tl` models pump ownership explicitly, because in this interpreter the
guest main thread is host main thread executing `run_interp()` (l.629) —
a loop that knows nothing about runloops. Define `tl_main_pump_state`:

```
MAIN_NOT_PUMPING      guest main thread is interpreting ordinary code
                      (or blocked in a non-pump host call)
MAIN_PUMPING_DISPATCH inside tl/host dispatch_main() (§4.4)
MAIN_PUMPING_RUNLOOP  inside a CFRunLoopRun-class host call, or a
                      tl-emulated runloop iteration (§4.5)
MAIN_IN_MAIN_BLOCK    a main-queue block is executing on main; further
                      main blocks wait (serial queue), runloop sources
                      are not serviced until it returns
```

Transitions into a pumping state happen **only** at intercepted pump call
sites (§3.2). This is the crucial semantic rule: `tl` must not pump "when
convenient" — e.g. opportunistically at every host-call boundary in
`run_interp()`. A block enqueued during setup would then run mid-`printf`
or mid-`malloc`, before the guest reaches its runloop, which no native
program can observe and several real programs depend on not happening
(they enqueue UI work before `NSApplicationMain` precisely so it runs
*after* app setup, inside the loop). Pumping anywhere except a pump site
is a correctness bug, not an optimisation.

Conversely, while `MAIN_NOT_PUMPING`, overdue main-queue work and
`dispatch_after(main)` timers simply wait. If main spins in guest code
for 10 s, a +50 ms main timer fires 9.95 s late — identically to a native
app whose main thread spins. `TL_MAX_STEPS` budgets and interpreter
slowdown make "late" more likely under `tl`, but lateness is never
incorrectness; *earliness* (firing before the deadline, or before a pump)
is.

### 3.2 Pump sites (where control may enter a pumping state)

| Guest call | Pump meaning in `tl` | Status |
|---|---|---|
| `dispatch_main()` | Permanent takeover of main thread (§4.4). Never returns. | New intercept |
| `CFRunLoopRun()` / `CFRunLoopRunInMode()` as a **host** call | Host runloop is the pump; host libdispatch `main_queue` must then be the queue in use (§4.5 mode B). | Needs host-CF broker (17 §6); until then, guest-pumped form below |
| `CFRunLoopRun*` implemented by **guest** CF code (interpreted) | Hook the specific guest import(s) the guest CF loop calls each iteration — in practice the *wait* primitive it blocks in (Mach port receive / `kevent` / `poll` shim). `tl` treats that wait as the pump opportunity: compute wait = min(runloop timeout, next main-timer deadline), service main queue, return. | v2 guest-CF world (17 §6.2) |
| `NSApplicationMain` / `UIApplicationMain` swallowed as host call | Equivalent to the host-`CFRunLoopRun` row: AppKit's loop becomes the pump. `tl`'s job is only to have chosen host-main-queue mode (§4.5) before entering it. | v3 broker (17 §6.3) |
| `tl`-emulated runloop (no guest/host CF at all) | CLI/headless only: `tl` itself loops — wait on (main-queue signal, next timer deadline) — and drains the `tl` main queue. Entered from the `dispatch_main` and headless-runloop intercepts only. | Phase 1 (§6) |

Explicitly **not** pump sites: `sleep`/`usleep`/`nanosleep` on main,
`read`/`accept`/`poll` waits, `pthread_join`, guest semaphore/futex waits,
ordinary host calls generally. Natively none of these service the main
queue; a background thread `dispatch_sync(main)` to a main thread parked
in `read()` deadlocks natively too. `tl` adding stealth pumping inside
them would create blocks running on a main thread that guest code
believes is blocked in a syscall — re-entrancy through every indirect
call the guest makes. (A *diagnostic* watchdog may notice and log such a
deadlock with all guest PCs; it must not "fix" it by pumping.)

### 3.3 Effects, scenario by scenario

**GUI-shaped guest** (`NSApplicationMain` → host/guest `CFRunLoopRun`):
`dispatch_async(main, ui_update)` from a global-queue completion handler
enqueues + signals the pump; the block runs on main at the next runloop
iteration boundary, serialised with event sources. `dispatch_after(main,
+200 ms)` fires into the queue at its deadline and runs at the first
iteration after expiry — if the runloop is blocked in its wait with a
timeout computed from a far-future timer, the main-queue-port/timer wake
must still interrupt it (host CF: automatic via the Mach port source;
`tl`-pumped: our wait set includes the timer deadline/next enqueue
signal, §4.5). If guest event handling itself blocks main for seconds,
GCD work queues behind it — native behaviour, and the reason the macOS
hang watchdog exists. `tl` should surface guest PCs on watchdog-style
hangs the same way `TL_MAX_STEPS` does, not pre-empt them.

**`dispatch_main` guest** (queue-only tool, or a GUI binary that never
launches AppKit): after setup, `dispatch_main()` is called and main
blocks never run again as *guest main() code* — only as dispatched
blocks. `dispatch_async(main, …)` from workers wakes the `tl`/host
dispatch loop; `dispatch_after(main, …)` chains (the classic
"re-arm a 16 ms timer from the main block" pattern) work because each
block completion returns control to the pump, which re-arms its wait
with the next deadline. If such a guest calls `dispatch_main()` *from a
background thread* or *twice*, host libdispatch asserts; `tl`'s intercept
checks `pthread_main_np()`/already-pumping state and fails loudly (§4.6)
rather than forwarding. If it calls `dispatch_main()` while a runloop
pump is already active (e.g. from inside a main block), that is the
two-owners case of §1.3 — diagnose, do not nest loops.

**Guest main never pumps** (plain CLI `main` that `dispatch_async`s to
main and then computes/returns/exits): blocks never run, timers never
fire, process exit discards them (§1.2). Acceptance test 2 (§7) pins
exactly this, because it is the behaviour most likely to be "helpfully"
broken by an over-eager pump-at-import-boundary implementation.

**Background thread `dispatch_sync(main, …)`**: completes iff main is
in a pumping state (or reaches one — the sync waits, main eventually
enters its runloop, block runs, sync returns). If main is busy in guest
code it completes *late*; if main is deadlocked on a lock the background
thread holds order-wise inverted, it completes never. Both match native;
`tl`'s contribution is observability (trace imports + guest PC dump),
not intervention.

### 3.4 Nested interpretation: pumping from inside a host call

Both real pump owners run **inside** a host call from the interpreter's
point of view. When guest main calls host `CFRunLoopRun` (mode B) or
host `dispatch_main()` (mode A, §4.4), control is deep in
`host_call_dispatch()` → `tl_host_call()` on the main host thread, with
the outer guest frame's authoritative state sitting in the
`_Thread_local cpu` (l.131). A main-queue block then enters the
interpreter *again, on the same host thread*, via the proxy trampoline
(§4.3). This nested entry — the same problem as any host→guest callback —
must:

1. **Save** the outer `cpu` wholesale (memcpy the struct), plus
   `g_cur_pc`/step-budget/fault-handler side state, and restore it
   byte-for-byte when the block returns. Today's `cpu`-as-global makes
   this a deliberate save/restore discipline, not a formality; field-by-
   field "restore the registers I touched" will eventually miss one.
2. Run the block on a **fresh guest stack** (pooled 8 MiB stacks as in
   `guest_thread_entry`, l.1506–1515, `LR = 0` sentinel, `x0 =` original
   guest block pointer — the block calling convention passes the block
   itself as the first argument). The outer stack is mid-`host_call`;
   the block must not unwind into it, and `longjmp`/ObjC-exception exits
   from a block are out of scope until agents 09/10 land their machinery.
3. Track a **nesting depth + in-block flag** per host thread, both for the
   self-`dispatch_sync(main)` guard (§4.6) and to reject absurd recursion
   (block → runloop → block → …) with a diagnostic instead of host-stack
   exhaustion.
4. On block return (`pc` reaches the 0 sentinel), **return to the host
   pump**, not to the outer interpreter: the proxy trampoline is host
   code called by libdispatch/CF; after restoring outer `cpu` it simply
   returns, and the host call that hosts the pump resumes its loop.

Fresh (non-nested) entry is the other case: a block executing on a
libdispatch **worker** thread has no outer guest frame on that thread, so
entry is like `guest_thread_entry` — reset `cpu`, fresh pooled stack,
`LR = 0` — with no save/restore. The trampoline must distinguish the two
by the per-thread in-interpreter flag, not by guessing from the queue.

---

## 4. Design

### 4.1 Shape of the interception

Extend the existing special-case pattern in `host_call_dispatch()`
(l.535) — `dispatch_*` joins `pthread_*` there, keyed on the import name
the interpreter already resolved at l.636–638:

```c
if (!strcmp(name,"dispatch_async"))      { tl_dispatch_async(cpu.x[0], cpu.x[1]); return; }
if (!strcmp(name,"dispatch_after"))      { tl_dispatch_after(cpu.x[0], cpu.x[1], cpu.x[2]); return; }
if (!strcmp(name,"dispatch_main"))       { tl_dispatch_main(); }   /* never returns */
if (!strcmp(name,"dispatch_get_main_queue")) { cpu.x[0] = tl_main_queue_handle(); cpu.pc = LR; return; }
…
```

`tl_dispatch_*` helpers live outside `host_call_dispatch` (queues,
proxies, timers — §4.2–4.5) and either forward a proxy to host
libdispatch (worker queues) or enqueue locally (main queue, mode A).
`return` here means "set `pc = LR` and continue interpreting", exactly as
the `pthread_create` shim does (l.546); `dispatch_main` alone never
returns (§4.4). Resolution (`resolve_symbol`, l.104) must be taught the
wrapper set *before* first use so a block-taking symbol never binds to
the raw host function through the generic path — a `dlsym`'d
`dispatch_async` in the import table (l.110) is precisely the hazard.

### 4.2 Block proxies and capture snapshots

For each guest block crossing to host execution, `tl` allocates a
**proxy record** and a **host block** whose `invoke` is a single
x86_64 trampoline function:

```c
typedef struct TlBlock {
    uint64_t  guest_block;     /* snapshot address (tl-owned copy)      */
    uint64_t  invoke;          /* guest arm64 invoke = entry pc         */
    uint64_t  orig_block;      /* guest address, passed as x0           */
    int       has_dispose;     /* guest dispose helper must run at end  */
    /* refcounted; retained by host block capture and by queue entry   */
} TlBlock;
```

- **Host block:** `isa = _NSConcreteGlobalBlock` (host symbol, the one
  `tl`'s own x86_64 code gets by compiling a block literal),
  `invoke = tl_block_trampoline`, single capture = `TlBlock *`. Because
  it is global/immutable, host `_Block_copy` is a retain, and host
  `invoke` receives the capture directly — no copy/dispose helpers on the
  host side at all. `tl_block_trampoline(TlBlock *b)` is ordinary host C
  called by libdispatch on worker (or, mode B, main) threads.
- **Snapshot:** at enqueue time, copy the guest block's `size` bytes
  (descriptor `size`, offset 8 in the descriptor) into `tl`-owned host
  memory. Global blocks need no copy (immutable, no captures) — retain
  the guest address. Heap blocks (already `_Block_copy`'d by guest code,
  recognised by `flags & BLOCK_HEAP`) are retained by bumping `tl`'s
  refcount on the guest address, with the guest `_Block_release`
  intercept (§6) honouring `tl` holds. Stack blocks take the full copy
  path below.
- **Copy-helper emulation (the hard part, phased):** if
  `flags & BLOCK_HAS_COPY_DISPOSE`, the block's guest copy helper must
  run against the *snapshot* (dst = snapshot, src = original) so
  `__block` boxes are reboxed and objects retained — captures of
  `self` (ObjC) and `__block` counters are common in real GCD code, so
  this cannot be waved away for GUI guests. Running the helper means a
  §3.4-style interpreter entry on the *current* thread at enqueue time
  (nested inside this very `dispatch_async` host call), with the helper's
  outbound `_Block_object_assign` imports intercepted: assign-kind
  `BLOCK_FIELD_IS_BLOCK` recurses into snapshot/proxy creation,
  `BYREF` points the snapshot at a `tl`-copied box, `IS_OBJECT` is a
  guest-runtime retain (word at the pointer — for the v2 guest-ObjC world
  of agent 17 §6.2, a guest refcount bump, never a host `objc_retain`).
  Phase 1 (§6) ships *without* copy-helper support and fails loudly on
  `HAS_COPY_DISPOSE` stack blocks (naming the block address/flags);
  the emulation above is the explicit phase-2 work item. Dispose is the
  mirror: after the block executes (or is dropped at teardown), run the
  guest dispose helper the same way, then free the snapshot.
- **`_Block_copy` / `_Block_release` intercepts** (guest imports of the
  same names, today bound to host libSystem): for a *guest* block
  (address in guest regions, `isa` one of the `_NSConcrete*` symbol
  addresses the loader bound), `_Block_copy` returns the snapshot or a
  bumped-refcount guest heap copy per the helper rules above;
  `_Block_release` decrements. For a *host* block (a proxy, which guest
  code should never see — proxies exist only between `tl` and host
  libdispatch) these never fire. Detection rule: block pointer in
  `in_regions()` **and** `isa ∈ {host _NSConcreteStackBlock/Global/
  MallocBlock addresses}` — both halves required, since guest code may
  `malloc` arbitrary memory that merely begins with a plausible `isa`.

### 4.3 The trampoline: entering the interpreter from a host thread

`tl_block_trampoline(TlBlock *b)` (and its `_f` sibling for
`dispatch_*_f`: entry pc = guest function pointer, `x0 = ctx`):

1. Look up the host thread's entry state. If already inside the
   interpreter (main-queue block during a host pumpsite, §3.4): save
   `cpu` + side state, bump nesting depth, check the depth cap.
   If a fresh libdispatch worker: register a transient guest-thread
   context (mirror of `guest_thread_entry`'s `ThreadCtx`, l.523) so
   guest `pthread_self`/`errno` TLS behave per-invocation; reset `cpu`.
2. Lease a guest stack from the **stack pool** (8 MiB + guard page,
   `mmap`/`mprotect` as l.1507–1510, pooled per depth-1 lease — GCD
   blocks are far more frequent than `pthread_create`, per-block `mmap`
   is not acceptable). `sp` 16-byte aligned, `x0 = guest block`
   (or `ctx` for `_f`), `x30 = 0`, `pc = invoke`.
3. `run_interp()` until `pc == 0`. A block that calls guest `exit` never
   returns here (host `_exit` path, as today — process-lifetime, correct);
   a block that calls guest `pthread_exit` must be intercepted by the
   in-block flag and converted to "return from block now" (§4.6), *not*
   forwarded to host `pthread_exit`, which would kill a libdispatch pool
   thread (or, on main, the app) permanently.
4. Restore outer `cpu` if nested; release the stack to the pool; run the
   guest dispose helper if any (§4.2); drop the `TlBlock` refcount; return
   to libdispatch. Any fault inside the block reports guest PC through
   the existing `run_interp` paths (l.646, l.1498) — the trampoline must
   not swallow `run_interp`'s error return into silence.

`dispatch_sync`'s happens-before comes free on the host-queue path
(libdispatch implements it); on the `tl`-main-queue path (§4.5) the
enqueue/dequeue hand-off goes through a host mutex/condition pair, giving
the same host-level synchronisation before the interpreter re-enters.

### 4.4 `dispatch_main()`

Intercepted by name; phase by phase:

- **Mode A (tl-owned main queue, §4.5) — the phase-1 implementation.**
  `tl_dispatch_main()`: assert main thread + not already pumping +
  `MAIN_NOT_PUMPING`; set `MAIN_PUMPING_DISPATCH`; loop forever:
  wait until (main queue non-empty) OR (next main timer deadline reached)
  OR (signal/exit pending), using a host condition variable with a
  monotonic-clock timeout; then pop one main block, set
  `MAIN_IN_MAIN_BLOCK`, run it via the §4.3 trampoline-entry (nested —
  main is inside this host call), loop. This is a faithful small
  reimplementation of the host loop for the *queue+timer* subset, and it
  is fully testable headlessly (§7 test 3). It never returns, matching
  the contract; process termination comes from a block calling
  guest/host `exit`, a fault, or signals.
- **Mode B (host main queue).** `tl_dispatch_main()` calls host
  `dispatch_main()` directly; host blocks (proxies) run on main inside
  it via §4.3 nested entry. Use only when a host runloop will *never* be
  the pump, and prefer mode A anyway unless a host API is observed
  dispatching to the host main queue behind `tl`'s back.

Either way: calling `dispatch_main()` from a non-main host thread, from
inside a main block, or while `MAIN_PUMPING_RUNLOOP` is active is a
guest bug `tl` diagnoses (`tl: dispatch_main called while …`, exit 126
class, consistent with `run_interp`'s existing loud failures) instead of
forwarding into undefined host state.

### 4.5 Main-queue ownership: the one real design fork

| | Mode A: `tl`-owned main queue (phase 1) | Mode B: host main queue (broker era) |
|---|---|---|
| `dispatch_get_main_queue()` returns | Address of a static `tl` sentinel struct (never dereferenced by guest) | Real host singleton |
| `dispatch_async(main,…)` | Append `TlBlock` to `tl` list; signal pump condvar | `host dispatch_async(hostMain, proxy)` |
| Pump | `tl` loops (§4.4, §3.2 guest-CF hook) drain the list on main | Host `dispatch_main()` / host `CFRunLoop` drains natively |
| Host APIs dispatching to main queue (future Foundation broker) | **Breaks**: host code sees the sentinel pointer as a queue → crash. Every host entry point taking a `dispatch_queue_t` must be wrapper-listed first. | Works transparently |
| Guest code passing the handle to a non-intercepted host API | Same breakage, mirrored | Works |
| Testability today | Full (CLI fixtures, §7) | Needs host CF/pump to exercise main queue at all |
| Risk | Two divergent "main queues" if mixed with host APIs carelessly | Nested-entry (§3.4) is load-bearing from day one; `dispatch_main`+runloop double-ownership footguns |

**Decision:** mode B is the target topology for GUI guests, matching
`19-eventloop.md` §6.1–6.2 (host main queue; host `[NSApp run]` pump for
GUI, host `dispatch_main()` pump for CLI). Mode A is permitted only as
the phases-1–2 interim for guest-only/headless GCD, where no host
framework calls exist yet (true of Amdora today). Either way the mode is
chosen **before** `main` runs guest code and locked for the process
lifetime, and mode A must be retired — never left shadow-running — the
moment any host `CFRunLoop`/`NSApplicationMain` pump is brokered
(agent 17 §6.3), because then host AppKit/Foundation code legitimately
enqueues to the host main queue and a `tl` shadow queue would strand
that work forever. Mixing modes per-queue is forbidden:
`dispatch_get_main_queue()` must return the same kind of handle for the
life of the process, or guest code comparing/caching queue pointers
across an AppKit launch breaks observably. The env knob for tests
(`TL_GCD_MAIN=tl|host`, default per phase) exists only to A/B the
fixtures of §7.

`dispatch_sync(main, …)` in mode A: enqueue block + a completion
flag/condvar in the *calling* (background) guest thread's hijacked host
call; signal the pump; wait on the condvar. If main is not pumping and
never will be, this waits forever — native-equivalent (§3.3). A
`tl`-internal watchdog (`TL_TRACE_IMPORTS=2` builds) may log the waiting
PC + main thread's PC; it never times the sync out (there is no timeout
in the API to honour).

### 4.6 Guards the wrappers must enforce (host would, `tl` must not rely on it)

- `dispatch_sync`/`dispatch_sync_f` **to the main queue from the main
  thread** (including from inside a main block, via the in-block flag):
  loud abort with both PCs — never inline-run, never forward-and-hang.
- `dispatch_sync` to the **same serial queue** the caller is currently
  executing on (tracked per proxy entry: `tl_current_queue` thread-local,
  set by the trampoline, cleared on exit): same treatment. This applies
  to custom serial queues too, not just main.
- `dispatch_main()` misuse (§4.4), `dispatch_release` of the main queue
  (no-op natively; in mode A, releasing the sentinel is a no-op — guest
  code that retains/releases the singleton must not corrupt `tl` state),
  retain/release imbalance on `tl`-created custom queues (mode A keeps
  queue objects `tl`-owned for *all* queues only if host forwarding is
  also wrapped — see §4.1: in phase 1 custom/global queues forward to
  host, so their lifetime stays host-managed and only the main sentinel
  is `tl`-owned).
- Queue/QoS arguments that are guest *pointers to structs* rather than
  opaque handles (e.g. future `dispatch_queue_attr` objects): treat as
  unsupported-till-audited, fail loud. Today's attr is bitmask constants,
  which forward bit-exact.

### 4.7 Guest-visible identity inside blocks

Inside a trampoline-entered block, guest code must observe: main-queue
blocks → `pthread_main_np()` true, `pthread_self()` = guest main thread;
worker blocks → a distinct, stable-for-the-block guest thread identity
(pool-thread reuse across blocks is acceptable and mirrors libdispatch);
`dispatch_get_current_queue()` (deprecated but still linked) → the queue
the block was dispatched to, which in mode A means `tl` synthesises it
from the trampoline's queue argument rather than asking host libdispatch
(whose answer would be a host queue the guest never named). `TL` (guest
TLS) `errno` cells: reset/sync at trampoline entry and exit exactly as at
host-call boundaries today, keyed by the transient context of §4.3 step 1.

---

## 5. `dispatch_after` timers in `tl`

### 5.1 Two delays, always

`dispatch_after(when, queue, block)` decomposes into *deadline* →
*enqueue* → *queue execution*. Only the first transition is hitched to
the clock:

| Target queue | At deadline | Then |
|---|---|---|
| Global/custom (host) | Host timer fires, block enqueued | Runs on next worker availability — **independent of main-thread pumping** |
| Main, mode B (host) | Host timer fires, enqueued to host main queue, main port signalled | Runs at next host pump iteration (§3.3) |
| Main, mode A (`tl`) | `tl` timer wheel (§5.2) moves the block to the main-queue tail and signals the pump condvar | Runs at next `tl` pump iteration; if no pump is active, it sits in the queue **already expired** until a pump starts — including a pump started late by `dispatch_main()` after the deadline |

Tests and users must therefore assert `dispatch_after(main, …)` timing
only in the presence of a named pump. "Timer didn't fire" with main in
`MAIN_NOT_PUMPING` is the correct result, and §7 test 2 pins it.

### 5.2 Mode-A timer implementation (main queue)

- One `tl` deadline list, sorted by `(deadline_ns, seq)`, guarded by the
  pump mutex. `dispatch_after(when, main_queue, block)` snapshots the
  proxy (§4.2), decodes `when` (§5.3), inserts, signals the pump (a timer
  earlier than the current wait deadline must shorten the wait — the
  condvar signal + recompute-deadline pattern).
- The pump loop (§4.4) waits with timeout = `min(next_deadline − now,
  ∞)` on a **monotonic** host clock (`clock_gettime(CLOCK_MONOTONIC)` /
  `mach_absolute_time` converted via `mach_timebase_info` — `tl`'s own
  x86_64 code, no guest involvement). On wake: move every entry with
  `deadline ≤ now` to the main-queue tail **in list order** (deadline,
  then insertion sequence — the order §1.4's host batch-wakeup
  approximates), then drain the queue serially. Entries whose deadlines
  passed during a long main block run immediately after it, before any
  newly-enqueued lower-priority work — there is no priority between
  expired timers and queue tail, only FIFO of enqueue moments, and timer
  enqueue moment is their deadline-crossing processing time in the pump.
- Self-re-arming chains (`dispatch_after` from inside a main block) need
  no special path: the block enqueues a future entry; the pump's next
  wait recomputes from it. The classic bug to avoid is computing the
  pump timeout *before* running blocks and sleeping past a deadline the
  just-run block armed — recompute at every loop top.
- No virtual clock: `TL_MAX_STEPS` slows guest progress against real
  time (§3.1). Timers use host real monotonic time, full stop. A guest
  that "sleeps 100 ms" via `dispatch_after` while interpreting slowly
  will observe the timer already expired at its next pump — native apps
  on slow machines behave identically.

### 5.3 Deadline decoding

`when` is a `uint64_t` ns timestamp. `tl` decodes: high bit set →
walltime epoch (`dispatch_walltime` result; convert via
`CLOCK_REALTIME` at pump time — accept host-style early/late across
clock steps, §1.4); `when == DISPATCH_TIME_FOREVER` (`~0ULL`) → never
fires (insert as infinite, or drop with trace — it can only be observed
via the block never running, so either is conforming; dropping is
simpler and leak-free); otherwise uptime-epoch ns, where
`dispatch_time(DISPATCH_TIME_NOW, delta)` has already been computed by
the *host* function `tl` forwarded (§2) — `tl` compares uptime-ns values
from the same clock `dispatch_time` used, so no epoch conversion is
needed on this path. Negative/overflowed deltas arrive as past
timestamps and fire at the next pump opportunity, matching §1.4. Width
trap: `dispatch_time`'s delta is `int64_t` nanoseconds — a guest passing
`seconds * 1e9` computed in 32-bit has already overflowed *itself*;
`tl` just honours the resulting timestamp.

For **worker queues** in phase 1, `dispatch_after` forwards to host
libdispatch with the proxy block and the untouched `when` — host handles
flavour decoding, coalescing and sleep/wake. The `tl` wheel exists only
for the main queue (mode A), because only there does `tl` own the pump
that the wheel must wake.

### 5.4 Adjacent timer APIs (explicitly later)

`dispatch_source` timers (repeating/coalescing timers with leeway,
cancellation via `dispatch_source_cancel`, event handler on a target
queue), `dispatch_block_create` + `dispatch_block_cancel`, and
`dispatch_walltime`-driven sources are **not** phase-1 scope. They reuse
exactly this note's proxy (§4.2), trampoline (§4.3) and wheel (§5.2)
once those exist; until then the wrapper set fails them loudly (§6)
rather than forwarding a guest handler block to host libdispatch.

---

## 6. API tiers and phasing

Tiers are per-symbol interception decisions in `host_call_dispatch()` /
`resolve_symbol()` (§4.1). "Forward" = existing generic path is correct
as-is. "Wrap" = `tl` intercept + proxy (§4.2–4.3), then host call.
"Emulate" = `tl` implements (§4.4–4.5, §5.2).

| Symbol(s) | Tier | Notes |
|---|---|---|
| `dispatch_get_main_queue` | Emulate (A) / Forward (B) | §4.5; locked per-process |
| `dispatch_get_global_queue`, `dispatch_queue_create` | Forward | Opaque host handle round-trips through guest memory |
| `dispatch_queue_get_label/qos_class`, `dispatch_get_current_queue` (guest-caller side) | Forward, except current-queue synthetic answer in mode A (§4.7) | Label strings are host pointers guest may read — same VA space |
| `dispatch_retain`, `dispatch_release`, `dispatch_set_target_queue` | Forward (host queues) / no-op guard (main sentinel) | §4.6 |
| `dispatch_time`, `dispatch_walltime` | Forward | Pure scalar → scalar; `tl` consumes the result (§5.3) |
| `dispatch_async`, `dispatch_sync` (+`_f`) | Wrap (+ Emulate for main in mode A) | Proxy snapshot §4.2, trampoline §4.3, self-sync guard §4.6 |
| `dispatch_after` | Wrap / Emulate-for-main | §5 |
| `dispatch_once`, `dispatch_once_f` | Wrap | Proxy block; token pointer forward-as-is (host atomics on guest VA) |
| `dispatch_main` | Emulate (A) / Forward-forever (B) | §4.4; never returns either way |
| `dispatch_group_create/async/notify/wait`, `dispatch_apply`, `dispatch_barrier_async/sync` | Wrap (phase 2) | All reuse proxies; group wait from main must not pump (§3.2) — it blocks like `pthread_join` |
| `dispatch_source_create/set_*`, `dispatch_block_create/cancel` | Wrap (phase 3, §5.4) | Handler blocks via the same trampoline |
| `_Block_copy`, `_Block_release`, `_Block_object_assign/dispose` | Wrap for guest blocks | §4.2; host blocks (proxies) never reach guest |
| `_NSConcreteStackBlock/Global/MallocBlock` (data symbols) | Forward (binding only) | Loader binds host addresses; detection rule §4.2 relies on this |

**Phase 0 (safety, immediate):** wrapper/deny list in resolution so no
block-taking `dispatch_*` or guest-block `_Block_copy` reaches raw host
libdispatch via the generic path; intended-supported symbols resolve to
`tl` stubs that fail loudly (`tl: dispatch_async unsupported (phase 0)`,
exit 126 class) instead of a host crash. Scalar forwards above are
unblocked from day one — a guest that only creates queues and computes
times works today.

**Phase 1 (headless GCD):** proxy snapshot for global blocks and
no-copy-helper stack/heap blocks (loud failure on `HAS_COPY_DISPOSE`,
§4.2); trampoline with fresh/nested entry (§4.3–4.4); host global/custom
queues; `tl` main queue + `dispatch_main` pump + `dispatch_after` wheel
(mode A, §4.4–5.2); guards (§4.6). Exit criterion: §7 tests 1–6.

**Phase 2:** copy/dispose-helper emulation (§4.2), groups/apply/barriers,
guest-`CFRunLoop` pump hook (§3.2 row 3). Exit criterion: §7 tests 7–8
plus a guest-CF-driven main-queue fixture when guest CF exists.

**Phase 3:** `dispatch_source` timers/handlers, mode-B host main queue
gated on the agent-17 broker, ObjC autorelease-pool-per-block behaviour
for v2 guest ObjC (libdispatch natively wraps ObjC blocks in a pool;
the trampoline must drain a *guest* pool around blocks in that world —
agent 17 §6.2 item 3 owns the pool model).

---

## 7. Verification

Native-behaviour checks to run **on the x86_64 host, natively**, before
trusting any of this (they pin §1's contract on the target macOS rather
than on memory): main-sync-from-main diagnosis; `dispatch_after(main)`
with/without pump; `dispatch_main` + timer chain; coalescing tolerance
under load. Then `tl` fixtures in `tests-src/` style, each run under a
wall-clock timeout harness (`TL_MAX_STEPS` alone cannot bound a pump
loop — it is host code, not guest instructions):

1. **Global async:** `dispatch_async(global, ^{ atomic-inc; })` ×N with a
   `dispatch_group`/semaphore wait on guest main; exact total printed.
2. **Main without pump:** `dispatch_async(main,{flag=1})` then print
   `flag` (expect 0) and return; expect process exit 0, block never ran.
3. **`dispatch_main`:** enqueue main block + `dispatch_after(main,50ms)`
   block that checks order/flag and `exit(7)`; call `dispatch_main()`;
   expect exit 7, elapsed ≥ 50 ms, `dispatch_async` block before timer
   block. (Never returns on success path — exit comes from the block.)
4. **`dispatch_after` floors:** global-queue afters at 0/+30 ms record
   `mach_absolute_time` deltas; assert ≥ deadline (generous upper bound),
   zero/negative-delta fires promptly; `DISPATCH_TIME_FOREVER` never fires.
5. **`dispatch_sync` to main from background** while main is in
   `dispatch_main` (test 3 variant): bg completes, flag visible after sync.
6. **Self-sync guard:** `dispatch_sync(main,…)` on main → loud diagnostic
   + nonzero exit within the timeout (not a hang).
7. **Stack-block capture:** function-scope `__block` counter +
   `dispatch_async(global)` capturing it, function returns, group-notify
   prints final value (phase-2 copy-helper path; phase-1 must fail this
   loudly per §6, which is itself the test).
8. **Guest-pump row (§3.2):** when a guest runloop exists, main blocks +
   main timers run only across its iterations; a finite-timeout
   `CFRunLoopRunInMode` equivalent returns at the earlier of its timeout
   and the next main-timer deadline.

`TL_TRACE_IMPORTS=1` on every fixture: the trace must show each
`dispatch_*` hitting its phase-appropriate tier — a raw host address for
a Wrap-tier symbol is a phase-0 regression, full stop.

---

## 8. Risks and open questions

- **Copy-helper emulation (§4.2) is the long pole.** `__block` reboxing
  and object retains inside guest helpers — which themselves call
  `_Block_object_assign` back into `tl` — are easy to get subtly wrong
  (double-retain leaks are benign; use-after-dispose is not). Owner:
  whoever lands phase 2; needs fixtures with nested blocks and `__block`
  capture mutation from two queues before it is declared done.
- **Mode A/B switch (§4.5) must happen exactly once, before guest
  `main`.** If the agent-17 broker decision lands later, processes
  launched before it are mode A forever — fine — but the *code* path
  must not allow a mid-process flip when AppKit first loads. Gate on a
  build/launch-time fact, verified by a fixture that pumps the main
  queue both ways and asserts one handle identity.
- **Host dispatch thread stack size.** libdispatch workers have modest
  stacks; guest blocks with deep recursion (interpreted, hence host-
  stack-hungry per guest frame — cf. agent 04 recursion risks) may blow
  the *host* worker stack even though the leased guest stack is 8 MiB.
  The trampoline should run `run_interp` on an alternate host stack or
  accept a documented depth limit; measure with a recursive-block fixture.
- **`pthread_exit`/`exit`/`abort` from blocks (§4.3 step 3)** interact
  with agents 09/10's fault/longjmp design; until those land, the
  convert-`pthread_exit`-to-return rule is a stopgap that must be
  revisited, particularly for main-queue blocks (native: `pthread_exit`
  on main kills the app thread — there is no return-to-pump afterwards).
- **QoS propagation:** forwarding blocks to host queues carries QoS
  naturally; mode-A main queue ignores QoS entirely (correct for the
  singleton, but `dispatch_set_target_queue` games by guest code onto
  the sentinel will be silently meaningless — trace-log them).
- **Open:** does any target GUI guest call `dispatch_main()` *and*
  `NSApplicationMain` (sequentially, the second unreachable — §1.3), or
  is it strictly one pump per binary? A corpus grep of guest imports
  (`tl-list-imports`) answers this cheaply and decides whether mode-B's
  `dispatch_main` path is ever exercised. Similarly: are `dispatch_source`
  timers used by the GUI corpus, pricing phase 3?

---

## Appendix — symbol inventory (this note's deliverable)

New `tl` surface: `tl_dispatch_async/_sync/_after/_once(+_f)`,
`tl_dispatch_main`, `tl_main_queue_handle`, `tl_block_trampoline`,
`tl_enter_guest_block` (generalised from `guest_thread_entry`, l.1504),
capture snapshot/copy-helper emulation (§4.2), mode-A main queue + timer
wheel + pump loop (§4.4–5.2), guards (§4.6). Intercepts added to
`host_call_dispatch()` per §6's table; phase-0 deny/wrap list in
`resolve_symbol()` (l.104) so the generic path never reaches a
block-taking host symbol with a guest block. No host private libdispatch
symbols are depended upon (§1.3 note). Suggested homes when
implemented: `src/gcd.c` (queues/proxies/timers/pump) beside the
existing pthread shims in `src/tl.c` — design only; this document
creates no code.

**One-line summary:** *Host libdispatch runs the workers and the clocks
behind block proxies; `tl` owns the main thread and decides when —
and only when — it pumps, which is what makes `dispatch_async(main)`,
`dispatch_main`, and `dispatch_after(main)` mean the same thing under
translation as they do natively.*
