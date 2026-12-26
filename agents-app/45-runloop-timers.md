# 45 — Runloop Timers & Observers: Guest Selectors Behind a Host IMP Trampoline

**Verdict up front:**

- **Never hand a guest IMP, guest callback, or guest context function to a
  host timer/observer.** The host runloop will call it natively, on the
  runloop thread, at fire time — and guest code is not host code. Every
  such pointer must be replaced by a host-native shadow and bridged back
  through an IMP trampoline that re-enters the interpreter.
- **Use the host `CFRunLoop`/`NSTimer` as the timing engine; the translator
  owns identity, retention, and dispatch.** Scheduling creates a
  host-side timer whose callback is a small native function and whose
  context is a translator record. The record — never guest memory — is
  what retain/release/copyDescription operate on. At fire time the
  record drives a guest invocation: `objc_msgSend` for the NSTimer
  selector variant, a direct guest call for the `CFRunLoopTimer`
  callback, a block invoke for the block variant, and the same shape
  for runloop observers.
- **A translator-owned emulated runloop is the fallback, not the primary
  path** (§9): only for pure-C guests with no host Foundation loaded.
  It diverges on sources, wakeup, and nested runs, and must be labelled
  as such in traces.

Assumes: guest→host trampolines (`agents/07-trampolines.md`), the guest
Objective-C runtime emulation and type-encoding dispatch of
`agents/17-frameworks-gui.md` §6.2 items 1–3, and guest block handling.
Until the runtime emulation exists, only the pure-C `CFRunLoopTimer` /
`CFRunLoopObserver` surface (via symbol interposition) is reachable;
the `NSTimer` selector path needs a guest runtime to message against.

---

## 1. API scope

| Surface | In scope here | Notes |
|---|---|---|
| `CFRunLoopTimerCreate` / `Invalidate` / `GetNextFireDate` / `SetNextFireDate` | ✅ | Shadow-timer path (§5.1) |
| `CFRunLoopAddTimer` / `RemoveTimer` / `CFRunLoopTimerGetContext`-style accessors | ✅ | Must return guest-shaped context, never the host shadow (§4) |
| `+[NSTimer scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:]` | ✅ | Proxy-target + IMP trampoline (§5.2) |
| `+[NSTimer scheduledTimerWithTimeInterval:repeats:block:]` | ✅ if blocks land | Block record variant (§5.3) |
| `-[NSTimer initWithFireDate:interval:target:selector:userInfo:repeats:]`, `addTimer:forMode:`, `fire`, `invalidate`, `isValid`, `fireDate`, `timeInterval`, `userInfo`, `tolerance` | ✅ | All route through the same record (§4, §7) |
| `CFRunLoopObserverCreate` / `AddObserver` / `RemoveObserver`, activities `Entry…Exit` | ✅ | Shadow-observer path (§5.4) |
| `CFRunLoopRun` / `RunInMode` / `Stop` / `WakeUp` / `GetCurrent` / `GetMain` / `AddCommonMode` | ✅ plumbing | Guest-visible runloop handle mapped to host runloop (§4); the run itself is a host call blocked inside the guest→host trampoline (§8) |
| `NSTimer` subclasses, `NSRunLoop` source APIs (`addPort:`, `addSource:`), `CFRunLoopSource` | ❌ | Sources get their own agent; timers must not depend on them |
| Timer coalescing quality (`tolerance` honouring) | ⚠️ best effort | Forwarded to the host timer; no translator-side coalescing in v1 |

## 2. Why pass-through crashes — four pointers that must never cross

A guest timer schedule involves four guest pointers. The host runloop
treats all four as native. Each fails differently:

1. **The IMP/callback itself.** `NSTimer` stores target+SEL and fires via
   host `objc_msgSend`; `CFRunLoopTimerCreate` stores a
   `CFRunLoopTimerCallBack` function pointer and calls it directly at
   fire time. In both cases the stored value, if guest, is a guest VA
   naming machine code in the guest architecture. The host will jump to
   it as native code: wrong-architecture bytes, wrong stack, no
   interpreter, immediate fault — on the runloop thread, far from the
   scheduling site that caused it. This is the same gap
   `agents/07-trampolines.md` §8/§11 lists as "reverse (host→guest)
   callback trampolines": a design for that mechanism is the whole
   content of §6 below.
2. **The context function pointers.** `CFRunLoopTimerContext` is
   `{version, info, retain, copyDescription, release}` — three of those
   fields are guest function pointers. `CFRunLoopTimerCreate` calls
   `retain(info)` synchronously; invalidation calls `release`;
   `CFCopyDescription` calls `copyDescription`. Handing the guest struct
   to the host means the host dereferences guest memory and calls guest
   code from inside CF, possibly on an arbitrary thread, possibly while
   holding CF-internal locks. Same for `CFRunLoopObserverContext`.
3. **Target and selector (NSTimer variant).** Even with a native IMP
   problem solved, the guest `id` target and guest `SEL` are meaningless
   to the host runtime: host `retain` on a guest object corrupts both
   runtimes' bookkeeping (`agents/17-frameworks-gui.md` §3.2), and a
   guest selector pointer is not the host's interned selector for the
   same name. Host `objc_msgSend` with either is undefined behaviour,
   not a clean miss.
4. **The returned timer/runloop handles.** Guest code receives an
   `NSTimer*`/`CFRunLoopTimerRef`/`CFRunLoopRef` and later passes it
   back (`invalidate`, `addTimer:forMode:`, `CFRunLoopAddTimer`,
   equality checks, dictionary keys). Raw host pointers stored in guest
   memory are forgeable, comparable, and retainable by guest ARC —
   none of which host pointers survive. Identity must be mediated (§4).

**Rule:** the only guest pointers allowed to cross into host structures
are opaque record IDs inside translator-owned, host-native structs.
Everything callable is replaced; everything retainable is re-retained
through the guest runtime by the translator, on the translator's
schedule, not the host's.

## 3. Architecture: host timing, translator identity

```
guest schedule call                host side                          guest fire
───────────────────                ─────────                          ──────────
CFRunLoopTimerCreate(...) ─┐       CFRunLoopTimerCreate(hostCtx,      (fire time)
NSTimer +scheduledTimer... ├─► shim ├─► tl_host_timer_fire)  ─►  host runloop
CFRunLoopObserverCreate ───┘       (native cb + native ctx fns)      │ calls native cb
        │ guest args decoded                                         ▼
        ▼                                              tl_timer_dispatch(record)
TlTimerRecord { guest target/sel/block/callback,        ─► tl_guest_invoke_* (§6)
                guest ctx shadow, host timer,                       │ interpreter
                modes, refcount, state }                            ▼ guest IMP runs
```

Two shims, one record type per family:

- **Timer record** — one per guest timer, regardless of variant. The
  variant only changes how `tl_timer_dispatch` invokes the guest
  (§6.2). `NSTimer` and `CFRunLoopTimer` guest objects are thin
  guest-class proxies wrapping the record ID (§4).
- **Observer record** — same skeleton, no fire date; dispatch passes
  `(runloop, activity, info)` to the guest callback.

The host timer/observer is created with a **host context struct that
points at the record and provides host-native function pointers**:

```c
typedef struct TlHostTimerCtx {
    TlTimerRecord *rec;              /* strong: ctx retain bumps rec refcount */
} TlHostTimerCtx;

static void tl_host_ctx_retain(void *info)  { tl_record_ref(((TlHostTimerCtx*)info)->rec); }
static void tl_host_ctx_release(void *info) { tl_record_unref(((TlHostTimerCtx*)info)->rec); }
static CFStringRef tl_host_ctx_copy(void *info) {
    /* Synthesized description; guest copyDescription is NOT called (§7). */
    return CFStringCreateWithFormat(NULL, NULL, CFSTR("TlTimer(%p)"), info);
}
static void tl_host_timer_fire(CFRunLoopTimerRef t, void *info) {
    tl_timer_dispatch(((TlHostTimerCtx*)info)->rec);   /* §6; no locks held */
}
```

`CFRunLoopTimerContext.host_ctx = {0, &rec->host_ctx, tl_host_ctx_retain,
tl_host_ctx_copy, tl_host_ctx_release}` — built on the host heap, never
copied from guest memory. The guest context fields are copied
field-by-field into the record at schedule time (§5.1) and are only ever
called by the translator, through the interpreter, at moments the
translator chooses (§7).

## 4. Records and identity maps

```c
typedef enum TlTimerKind { TL_TIMER_CF, TL_TIMER_NSTIMER_SEL, TL_TIMER_NSTIMER_BLOCK } TlTimerKind;
typedef enum TlTimerState { TL_TIMER_VALID, TL_TIMER_FIRING, TL_TIMER_INVALID, TL_TIMER_DEAD } TlTimerState;

typedef struct TlTimerRecord {
    _Atomic int refcount;
    _Atomic TlTimerState state;
    TlTimerKind kind;

    /* host side */
    CFRunLoopTimerRef host_timer;        /* native callback = tl_host_timer_fire */
    CFRunLoopRef      host_runloop;      /* runloop it was added to (retained) */
    TlHostTimerCtx    host_ctx;          /* embedded; outlives host_timer */
    double            interval;          /* CFTimeInterval as scheduled */
    _Atomic uint64_t  guest_timer;       /* guest-visible handle, § below */

    /* guest side (all retained by the record, §7) */
    uint64_t guest_target;               /* NSTimer-sel only */
    uint64_t guest_sel;                  /* guest SEL; not a host SEL */
    uint64_t guest_user_info;            /* NSTimer variants */
    uint64_t guest_block;                /* NSTimer-block: retained copy */
    uint64_t guest_callback;             /* CF variant: guest fn ptr */
    struct {                             /* CF variant: shadow context */
        CFIndex version; uint64_t info;  /* info retained via guest fns, §7 */
        uint64_t retain, copy_desc, release;   /* guest addrs; never given to host */
    } guest_ctx;
    uint64_t repeat_count_left;          /* CF: 0 = fire once; ~0 = forever */
    /* modes: host CFString set for O(1) add/remove mapping, §8 */
} TlTimerRecord;
```

**Guest-visible handles.** Two cases, decided by the runtime agent's
state, either is acceptable if identity is stable:

- *Guest runtime exists (target state):* the guest `NSTimer` is a real
  guest-runtime object of a translator-registered `NSTimer` class whose
  methods (`invalidate`, `fire`, `userInfo`, …) are translator IMPs
  dispatched by the guest runtime's native-stub path. The object's
  payload word holds the record ID. `[timer userInfo]` inside a
  callback returns the original guest object, and `timer == scheduled`
  comparisons behave.
- *No guest runtime yet (CF-only CLI guests):* the handle is a
  synthetic guest address in a translator page. CF types are opaque, so
  guest code can store/compare/pass it back safely — but only because
  every entry point that accepts it is intercepted by a shim that maps
  handle→record. A guest that dereferences it as a struct faults; that
  is a guest bug and the fault report should name the record ID.

The same mapping applies to runloops: `CFRunLoopGetCurrent()` from guest
code returns a guest handle for the *host* thread's current runloop
(record created lazily per host runloop, keyed by the `CFRunLoopRef`).
`CFRunLoopRunInMode(guest_handle, …)` maps back to the host ref before
calling. Guest code must never receive a raw host `CFRunLoopRef` —
it would pass every equality test and break every shim.

Two maps, both guarded by one mutex that is **never held across a host
CF call or a guest invocation** (§6.4):

| Map | Key → value | Used by |
|---|---|---|
| `by_host_timer` | host ctx pointer → record | fire path (or just the ctx itself — prefer ctx, no lookup) |
| `by_guest_timer` | guest handle → record | `invalidate`, `GetNextFireDate`, `NSTimer` method IMPs |
| `by_host_runloop` | `CFRunLoopRef` → runloop record | `GetCurrent`, mode add/remove |

The fire path needs **no map lookup**: the host context embeds the
record pointer. Maps exist only for guest-initiated calls.

Modes are stored as a set of host `CFStringRef`s copied at add time
(`NSDefaultRunLoopMode`, `NSRunLoopCommonModes` → `kCFRunLoopCommonModes`,
custom guest `NSString*` contents copied to a host string). Guest mode
strings are read once, at schedule/add time, via the guest runtime —
never retained as guest pointers in host structures.

## 5. Scheduling paths

### 5.1 `CFRunLoopTimerCreate` + `CFRunLoopAddTimer`

1. Shim decodes guest args (signature table — see §10; `fireDate` and
   `interval` arrive as doubles in `d0/d1`, `flags`/`repeatCount` as
   integers). Copies the guest context struct field-by-field into the
   record; validates `callback` (if non-NULL) is inside a guest
   executable mapping. NULL callback + valid context is legal CF
   (timer still fires host-side; observers depend on it) — dispatch
   becomes a no-op fire.
2. **Retains `guest_ctx.info` exactly once**, by invoking the guest
   `retain` function through the trampoline if non-NULL (§6.3) —
   mirroring what `CFRunLoopTimerCreate` would have done natively.
   If `retain` is NULL, no retain (CF semantics for NULL retain).
3. Creates the host timer: allocator NULL, same absolute fire date
   (`CFAbsoluteTime` epoch is identical on both sides — no conversion),
   same interval, `repeatCount` forwarded (host handles repetition;
   the record mirrors the count only for `GetNextFireDate` after
   guest-side `SetNextFireDate` calls). Host callback =
   `tl_host_timer_fire`, host context = §3.
4. Returns the guest handle (§4). `CFRunLoopAddTimer` maps the handle,
   adds the host timer to the mapped host runloop with the mapped mode.

### 5.2 `NSTimer` target/selector scheduling

Entry points (`scheduledTimer…`, `initWithFireDate:…` + `addTimer:forMode:`)
arrive as guest `objc_msgSend` traffic, intercepted by selector in the
guest-runtime dispatch hook. The shim:

1. Decodes `(interval:double, target:id, selector:SEL, userInfo:id,
   repeats:BOOL)` from the type-encoded message (§10). Retains target
   and userInfo **through the guest runtime** (`objc_retain` in guest
   terms — the translator calls the guest runtime's retain
   implementation, never host `objc_retain` on a guest pointer).
2. Creates the record with `kind = TL_TIMER_NSTIMER_SEL`. Host timer
   created exactly as §5.1 (interval, repeats → `repeatCount` =
   repeats ? kCFRunLoopDefaultTimerRepeatCount-ish ∞ : 0 — use
   `LONG_MAX` semantics via host timer's own repeat handling, not a
   translator countdown, so `SetNextFireDate`/`fire` stay coherent).
3. Returns the guest `NSTimer` proxy object (§4). Scheduling variant
   additionally adds it to the current runloop in default mode;
   `init…` variant leaves it unscheduled until `addTimer:forMode:`.

At fire time there is **no cached IMP**: dispatch performs a guest
`objc_msgSend(target, sel, timer)` (§6.2), so a swizzled/replaced
method, a category added after scheduling, or a forwarded selector all
behave as Foundation behaves. An IMP cache keyed by
`(target class, sel)` is a permitted optimization only if invalidated
on category load / `method_setImplementation`; v1 does not cache.

Does the target need to respond at schedule time? Foundation does not
validate before firing; an unimplemented selector fails at fire time.
Mirror that: no schedule-time `respondsToSelector:` gate (log at trace
level if it fails), failure handling at fire (§6.5).

### 5.3 `NSTimer` block scheduling

As §5.2, but `kind = TL_TIMER_NSTIMER_BLOCK`: the record retains a
**copy** of the guest block (guest block-copy semantics — the caller's
stack block must not be assumed alive). At fire, the trampoline invokes
the block's `invoke` with the timer as sole argument (§6.2). If guest
blocks are not yet supported by the translator generally, this variant
is a loud unsupported diagnostic at schedule time — never a silent
drop of the block.

### 5.4 Runloop observers

`CFRunLoopObserverCreate` gets the §3 treatment verbatim: guest
context copied into an observer record (guest `retain` invoked once at
create if present — note CF calls observer-context retain at create),
host observer created with host callback `tl_host_observer_fire`:

```c
static void tl_host_observer_fire(CFRunLoopRef rl, CFRunLoopActivity act, void *info) {
    TlObserverRecord *rec = ((TlHostObserverCtx*)info)->rec;
    /* activity bitmask passes through unchanged; order is host-side */
    tl_guest_invoke_observer(rec, act);      /* §6.2 */
}
```

Activities (`kCFRunLoopEntry`, `BeforeTimers`, `BeforeSources`,
`BeforeWaiting`, `AfterWaiting`, `Exit`, `AllActivities`) are small
integers with identical values in guest and host CF — no translation.
`repeats == false` auto-removal, `order` tie-breaking, and common-mode
expansion are all host-CF behaviours the guest inherits for free;
the record's cleanup after a one-shot fire mirrors the timer path
(release guest `info` once, after dispatch returns).

## 6. The IMP trampoline: host → guest invocation

This is the mechanism §5 depends on. It is the reverse of the
guest→host gate in `agents/07-trampolines.md`: instead of marshalling
guest registers into a native call, it manufactures a guest register
file, runs the interpreter until the guest function returns, and
marshals nothing back (all three timer/observer signatures are `void`).

### 6.1 Entry invariants

`tl_guest_invoke_*` runs on whatever host thread the runloop fired on.
That thread may be (a) inside the interpreter, blocked in a host
`CFRunLoopRunInMode` call made by guest code, or (b) a host thread
whose runloop was spun by host/broker code and has never entered the
interpreter. Both must work with one code path:

```c
void tl_timer_dispatch(TlTimerRecord *rec) {
    TlCallbackFrame *frame = tl_callback_frame_push();   /* §6.4 */
    TlCpu *cpu = &frame->cpu;
    memset(cpu, 0, sizeof *cpu);
    cpu->sp = frame->guest_stack_top;                    /* §6.4, 16B aligned */
    cpu->x[30] = TL_CALLBACK_SENTINEL;                   /* return address */
    /* variant args (§6.2) written into cpu->x[] here */
    int rc = tl_run_interp_until(cpu, TL_CALLBACK_SENTINEL);
    tl_callback_frame_pop(frame);
    tl_timer_after_fire(rec, rc);                        /* §7 */
}
```

- **`x30 = TL_CALLBACK_SENTINEL`** — a reserved guest VA in a
  translator-owned page containing no guest code, checked **before
  fetch** by the interpreter loop (generalizing the existing
  `x30 = 0` thread-exit sentinel: `0` is too easy for a guest `ret`
  with a corrupted LR to hit accidentally, and nested callbacks need
  to distinguish *their* return from an outer frame's). A distinct
  sentinel per nesting depth is *not* needed if the frame stack (§6.4)
  pops on sentinel hit — one sentinel, frame-disciplined.
- **Fresh `TlCpu` per invocation**, zeroed except `sp`, `x30`, and the
  argument registers below. Callee-saved guest registers (`x19–x28`,
  `x29`) start zeroed: the callback is a leaf entry, like a thread
  start routine, not a continuation of any guest frame. In
  particular the *outer* guest CPU state (case (a) above) is saved by
  the guest→host gate and lives in the outer frame; the trampoline
  must never touch it.
- **Interpreter re-entry is nested and bounded.** Case (a) is
  interpreter → host runloop → trampoline → interpreter. Host stack
  depth grows by one interpreter activation per nesting level; the
  frame stack caps this (§6.4) and the host thread for any runloop
  that can fire guest timers must be created with an enlarged stack,
  exactly as guest threads already require.

### 6.2 Variant argument setup

All variants are `void` functions; only register setup differs.
`timer` below is the **guest handle** (§4) — guest code comparing its
`NSTimer` argument against the scheduled object, or passing it to
`userInfo`/`invalidate`, must see the same value it was given at
schedule time.

| Variant | Guest entry synthesized | Registers |
|---|---|---|
| NSTimer selector | guest `objc_msgSend(target, sel, timer)` — i.e. enter the guest runtime's dispatch, which resolves the IMP for `(target, sel)` *at fire time* | dispatch entry: `x0=target, x1=sel, x2=timer` |
| NSTimer block | block's `invoke` function | `x0=block, x1=timer` |
| CF timer callback | `guest_callback(guest_timer, guest_ctx.info)` | `x0=guest_timer, x1=info` |
| CF observer callback | `guest_callback(guest_runloop, activity, info)` | `x0=guest_runloop, x1=activity, x2=info` |
| Guest ctx `retain`/`release` | `fn(info)` | `x0=info` |

For the selector variant, "synthesize `objc_msgSend`" concretely means:
enter the interpreter at the guest runtime's `objc_msgSend` entry (the
same gate agent 17 §6.2 puts in the dispatch hook) with the registers
above and `x30 = TL_CALLBACK_SENTINEL`. If runtime dispatch finds no
IMP anywhere in the hierarchy/forwarding chain, §6.5 applies — the
trampoline does not pre-check `respondsToSelector:`.

Return values are discarded (`void` signatures); if a guest callback
misbehaves and leaves garbage in `x0`, nothing reads it.

### 6.3 Calling guest context functions (`retain`/`release`)

Same trampoline, `x0 = info`, single argument. Two timing rules make
this safe where handing the function to CF was not:

- `retain` is called by the translator **at schedule/create time, on
  the scheduling thread**, while that thread is already inside the
  interpreter (the schedule call arrived via guest→host dispatch) —
  nested entry as in §6.1(a), no locks held. The host shadow retain
  (§3) only bumps the record refcount and never calls guest code, so
  CF calling it at any later moment is harmless.
- `release` is called by the translator **once, at record death**
  (§7), on whichever thread drops the last record ref — which may be
  the runloop thread after invalidation. It goes through the full
  trampoline; record must be in `TL_TIMER_DEAD`-pending state with the
  guest `info` still valid, and the guest `release` runs *before* the
  record memory is freed. A guest `release` that (pathologically)
  schedules a new timer on the same runloop from within death: allowed,
  it creates a fresh record; it must not resurrect the dying one
  (state check in `tl_record_ref` fails — documented divergence from
  native CF, where retain-from-release is possible but never sane).

`copyDescription`: **not called.** A guest `copyDescription` returns a
guest `CFString*`, unusable by host CF packing it into logs. v1
synthesizes the §3 host string. Phase 2 may call the guest function,
copy the string bytes out, and build a host `CFString` — only if a
corpus guest demonstrably depends on description content.

### 6.4 Frame stack, guest stacks, locks

- **Per-host-thread frame stack.** `tl_self` (host TLS) gains a stack
  of `TlCallbackFrame { TlCpu cpu; uint8_t *guest_stack; size_t depth; }`.
  Push allocates a frame; pop resets the guest stack pointer to the
  frame's top (below) and destroys the `TlCpu`. Depth cap: 8 nested
  guest invocations per thread (timer firing inside an observer that
  spun a nested runloop inside a timer callback…). Exceeding it is a
  diagnostic + `abort` of that fire, never silent stack growth — a
  guest that recurses runloops infinitely is buggy, and unbounded
  host-stack growth turns it into a host crash with no guest PC.
- **Dedicated callback guest stacks.** Each frame gets its own guest
  stack allocation (1 MiB, guard page, registered in the guest mapping
  table) rather than pushing below the outer guest `sp`. Rationale:
  a callback that faults, `longjmp`s to an outer guest `setjmp`
  snapshot, or simply returns through a corrupted LR then damages only
  its disposable frame. Reuse across invocations at the same depth is
  fine because guest frames do not persist between fires (§8) — but
  the stack is reset, never shared between *live* frames. Lazy
  allocation: case (b) threads (§6.1) allocate on first fire.
  A guest callback that stores stack addresses (escaping `alloca`
  pointers, stack blocks) is already undefined across native fires;
  the reset does not make it worse, and this doc does not pretend
  otherwise.
- **No translator lock is held during guest invocation**, and no lock
  is held across host CF calls that can invoke callbacks
  (`CFRunLoopRunInMode`, `CFRunLoopTimerInvalidate` from a callback is
  legal and must not self-deadlock). Record state transitions are
  atomic; the map mutex is a leaf lock taken only to insert/erase/
  look up. Refcounting uses atomics, with the final-ref path doing
  teardown *after* releasing any lock.
- **Autorelease pools.** Each guest invocation is wrapped in a guest
  pool push/drain (agent 17 §6.2 item 3: pools drain at emulated
  runloop boundaries — a fire *is* such a boundary), so objects
  autoreleased by the callback die before returning to the host
  runloop. If host ObjC is involved on the broker side, the native
  callback body is likewise wrapped in a host `@autoreleasepool`.
  Guest exceptions (`@try/@catch` inside the callback) are guest
  business; an exception escaping the callback is §6.5.

### 6.5 Failure handling at fire time

| Situation | Behaviour |
|---|---|
| Selector unimplemented after full guest-runtime lookup/forwarding | Diagnostic naming target class, selector, record ID; one-shot timer dies (as it would); **repeating timer is invalidated after first failure** (documented divergence — native Foundation would throw/log every fire; a diagnostic-per-fire flood is worse). Runloop continues. |
| Guest callback/info pointer outside guest mappings (validated at schedule, freed since) | §6.1 entry check on `pc` before first fetch: diagnostic + same invalidate-and-continue as above. Never enter the interpreter at an unmapped PC. |
| Uncaught guest exception escapes callback | Diagnostic with selector/callback + record ID; timer invalidated; runloop continues. (Native behaviour propagates out of `CFRunLoopRun` — the translator cannot unwind a host runloop mid-fire any more safely than this; flagged known divergence.) |
| Unsupported instruction / interpreter fatal inside callback | Existing interpreter fatal path (exit 126 with guest PC). Not swallowable: the guest itself is broken, not just this timer. |
| Frame depth cap exceeded (§6.4) | Fire skipped, diagnostic, timer kept valid if repeating (next fire may succeed at lower depth). |
| `TL_MAX_STEPS` exhausted inside callback | Existing step-budget exit (124). The budget counts nested guest instructions too. |

## 7. Retention and lifetime

Who keeps what alive, and for how long. The invariant: **host structures
retain only records; records retain guest objects through the guest
runtime; guest-code invocation happens only from the trampoline.**

| Object | Retained by | Released when |
|---|---|---|
| Guest target (`NSTimer` sel) | Record, via guest-runtime retain at schedule | Invalidate, or after a one-shot fire *returns* (§ below) |
| Guest `userInfo` | Record, via guest-runtime retain | Same as target |
| Guest block (block variant) | Record holds a guest block **copy** | Same |
| `guest_ctx.info` (CF variants) | Record, via guest `retain(info)` if non-NULL (§5.1/§5.4) | Record death: guest `release(info)` called once (§6.3) |
| Record itself | Host timer/observer context (§3) + maps + guest handle table | Last ref: host timer invalidated & released, maps erased, then guest releases above run, then record freed |
| Host timer | Record + host runloop (CFRetain on add) | Invalidate path (§7.1) |

### 7.1 Invalidation, including from inside the callback

`-[NSTimer invalidate]` / `CFRunLoopTimerInvalidate` (record state →
`INVALID` atomically; second call is a no-op):

1. Host timer invalidated (`CFRunLoopTimerInvalidate` host-side) and
   removed from its runloop. Legal from within the host callback —
   CF explicitly permits invalidating a timer from its own callback.
2. Guest handle remains valid as an opaque value (guest code may hold
   it forever; `isValid` → `NO`, `fireDate` → the past/`distantFuture`
   per Foundation semantics — mirror host values through the record).
3. **Guest retains are released after the current fire returns**, not
   at invalidate time: if a callback invalidates its own timer and
   then touches `userInfo`, the objects must still be alive. The
   record's `FIRING` state defers teardown: `tl_timer_after_fire`
   checks `INVALID && !FIRING` before dropping guest refs. Symmetrically,
   a one-shot timer transitions `VALID → FIRING → INVALID` on return
   from its fire — `isValid` queried *inside* the callback still
   estimates `YES` for a one-shot until it returns, matching Foundation.

`fire` (manual): if unscheduled or invalidated, Foundation semantics
vary (`fire` on an invalid timer is a no-op log). Dispatch = direct
`tl_timer_dispatch` on the calling thread, bypassing the host timer;
the host timer's own schedule is *not* reset by a manual fire for
one-shots that haven't fired (Foundation: `fire` invokes immediately
and, for non-repeating, that is the fire). Record state handling
mirrors §7.1 step 3. `CFRunLoopTimerSetNextFireDate` forwards to the
host timer and updates the record's mirror; on a dead record it is a
logged no-op (native CF would be use-after-free — being forgiving
here hides guest bugs, so trace at warning level).

## 8. Modes, threads, and nested runs

- **Thread affinity is inherited, and must be recorded.** Timers only
  fire on a runloop that is actually run, on the thread that runs it.
  `scheduledTimer…`/`CFRunLoopAddTimer` capture `CFRunLoopGetCurrent()`
  **at schedule time, in the shim, on the scheduling thread** — that
  host runloop is the record's `host_runloop` forever (a timer cannot
  migrate runloops natively either; remove+re-add is the guest's job
  and maps to host remove+add of the same host timer). A guest
  secondary thread that schedules a timer and then spins its own
  runloop gets fires on that thread, with that thread's `tl_self` and
  callback stacks (§6.4) — verified by fixture 8 (§11).
- **Modes.** Add/remove per mode maps guest mode → host mode string
  (§4). `NSRunLoopCommonModes`/`kCFRunLoopCommonModes` is a single
  host constant — forward as-is. A timer added only to a custom mode
  must not fire while the default mode runs (fixture 5): this falls
  out of using the real host runloop, and is the strongest argument
  against an emulated loop as the primary path.
- **Nested `CFRunLoopRunInMode` from guest code** (a guest callback
  that spins its own inner runloop) is host-legal and trampoline-
  legal: each level pushes frames (§6.4). `CFRunLoopStop` from a
  callback stops the innermost run — host CF semantics, inherited.
  Observer `BeforeWaiting` callbacks that call `CFRunLoopWakeUp`
  similarly inherit host behaviour. The one prohibition: guest code
  must not call `CFRunLoopRun*` on a runloop record from a thread
  other than the one that owns it while it is already running —
  host CF already forbids concurrent runs of one runloop; the shim
  traces and forwards, letting CF be the arbiter.
- **Wakeup.** `SetNextFireDate` to an earlier date on a sleeping
  runloop: host CF wakes it (the runloop knows its next timer's fire
  date). No translator polling is involved in the primary path.

## 9. Fallback: translator-owned emulated runloop

Only when no host Foundation/CoreFoundation can be loaded at all
(pure-C guest personality): the translator keeps per-runloop timer and
observer lists, and `CFRunLoopRunInMode` becomes an interpreter-side
loop — compute the nearest fire date across the mode's timers, wait on
a host mechanism (kqueue timer / `poll` timeout), fire due timers via
§6, invoke observers at the §5.4 activities in order, repeat until
stop/timeout.

Inherited divergences (must be trace-logged once per run):

- No `CFRunLoopSource`s, mach ports, or dispatch sources are serviced —
  any guest depending on them stalls. (That guest needs the host path.)
- `BeforeWaiting`/`AfterWaiting` ordering is approximated by the wait
  call, not observed.
- Wakeup from another thread requires a wakeup pipe the shim must
  build; `CFRunLoopWakeUp` writes it.

This fallback exists so CF-only CLI guests with a single timer become
testable before the Foundation interposition of §5.2 lands. It shares
§4's records and §6's trampoline; only the timing engine differs.

## 10. Prerequisites from neighbouring agents

Hard dependencies, in the order they block fixtures (§11):

1. **FP arguments in guest→host marshaling** (`agents/07-trampolines.md`
   §7 deferred list). `scheduledTimerWithTimeInterval:` (double) and
   `CFRunLoopTimerCreate` (two `CFTimeInterval` doubles) are useless
   with zeroed `d0/d1`. The loader signature table needs entries:
   `_CFRunLoopTimerCreate` (ptr, d, d, i64, i64, ptr, ptr)→ptr,
   NSTimer selector encodings with `d`/`B` fields, `CFRunLoopRunInMode`
   (ptr, d, u8)→i32. This doc does not design FP marshaling; it
   cannot be tested without it.
2. **Guest ObjC runtime emulation + dispatch hook** (agent 17 §6.2
   items 1–2): selector interception for `+[NSTimer …]`, guest-runtime
   `objc_msgSend` entry for §6.2, guest retain/release calls, guest
   pool push/drain (§6.4), translator-registered `NSTimer`/`NSRunLoop`
   guest classes (§4).
3. **Guest blocks** (block-variant timer, §5.3) and a **reverse
   trampoline** generally — §6 *is* that design for the timer/observer
   signatures; `qsort` comparators and GCD callbacks should reuse
   `tl_callback_frame_push` rather than growing a second mechanism.
4. **Per-thread `TlCpu`** (the current single-file interpreter keeps
   one global CPU state and a `0` LR sentinel): §6.1 needs the
   per-thread, frame-stacked form. The sentinel check-before-fetch
   must be added to the interpreter loop.

## 11. Acceptance fixtures

All are headless guest programs (no windows); each asserts values in
guest code and prints a single PASS line, golden-compared.

1. **CF one-shot:** 50 ms timer, callback records `info` pointer and
   fire order vs. a 20 ms timer; asserts both fired, order correct,
   guest `retain`/`release` counters exactly 1/1 after return.
2. **CF repeating + self-invalidate:** 20 ms ×N, callback invalidates
   on the 5th fire; asserts no 6th fire after a 100 ms wait, and
   `release` ran exactly once, after the 5th callback returned.
3. **NSTimer selector:** guest class `-tick:` asserts argument `==`
   the scheduled timer, `[timer userInfo]` identity, `isValid` YES
   inside callback; invalidates itself; repeating stops.
4. **NSTimer block:** block scheduled inside a scope, scope's block
   released by guest before fire; block still fires once with the
   right timer (proves the retained copy).
5. **Modes:** timer A in default mode, timer B in custom mode
   `@"test"`: run default 100 ms → only A fired; run `@"test"` →
   B fires. Common-modes timer fires under both.
6. **Observers:** all-activities observer with `repeats=true` logs
   `Entry, BeforeTimers, …, BeforeWaiting, AfterWaiting, …, Exit`
   across one `CFRunLoopRunInMode` timeout; a `repeats=false`
   observer logging `BeforeTimers` fires exactly once across two runs.
7. **Nested complex:** `BeforeWaiting` observer adds a timer and calls
   `WakeUp`; timer callback calls `CFRunLoopStop`; asserts `Exit`
   observer saw the stop and the run returned. (Frame-stack depth ≥2.)
8. **Thread affinity:** secondary guest thread schedules a timer on
   its own runloop, spins it, asserts `pthread_self()` inside the
   callback equals the scheduling thread.
9. **Negative:** timer targeting an unimplemented selector → process
   survives, runloop continues, diagnostic names class+selector,
   repeating variant fires exactly once (the §6.5 invalidation).
10. **Stress:** 1 000 timers, same fire date; the first callback
    invalidates the odd half; asserts exactly the even half fired,
    no crash, no leaked guest retains (guest heap counters balance).

Exit criteria: fixtures 1–9 pass; fixture 10 passes with `TL_TRACE_TIMERS=1`
showing one schedule/fire/invalidate line per record event (the trace
env var is part of this design: schedule, fire, invalidate, guest
retain/release, and §9 fallback notices).

## 12. Failure-mode summary

| Situation | Result |
|---|---|
| Guest IMP/callback passed to host timer/observer directly | **Forbidden by construction** (§2–§3); only native shadow callbacks reach CF |
| Guest context `retain` NULL / `release` NULL | No guest call; record refcount only (§5.1) |
| Guest `copyDescription` set | Not called in v1; synthesized host description (§6.3) |
| Selector unimplemented at fire | Diagnostic + timer invalidated, runloop continues (§6.5) |
| Callback PC unmapped at fire | Diagnostic + invalidated, interpreter never entered (§6.5) |
| Invalidate own timer inside callback | Works; guest retains dropped after fire returns (§7.1) |
| Timer on a runloop that never runs | Never fires (correct); trace hint at schedule names the runloop mode set |
| Manual `fire` on invalid/unscheduled timer | Logged no-op (§7.1) |
| Nested runloop depth > 8 frames | Fire skipped + diagnostic (§6.4) |
| Guest code keeps timer handle after invalidate | Handle stays valid as opaque value; `isValid`/`fireDate` answer from record (§7.1) |

## 13. Risks and open questions

- **Host CF calling shadow retain/release on unexpected threads.**
  §3's host fns are pure refcount atomics on the record — safe from
  any thread CF chooses. Audit: no allocation or guest call may ever
  be added to them.
- **Guest `release` re-entering schedule (§6.3)** and guest callbacks
  that `CFRunLoopStop` a *different* runloop than the one firing them:
  both are native-legal oddities; v1 permits them and relies on host
  CF + record state checks for safety. If the corpus shows pain,
  revisit with per-case rules rather than pre-emptively forbidding.
- **Exception propagation divergence (§6.5)** is the largest known
  semantic gap vs. native Foundation. If a corpus app depends on
  exceptions escaping `CFRunLoopRun`, the alternative — unwinding the
  host runloop with a translated exception — needs a design of its
  own (guest exception machinery agent owns the vocabulary).
- **NSTimer subclassing by guest code:** a guest subclass overriding
  `fire`/init would intercept our shim if the shim is keyed purely on
  class+selector. The guest-runtime dispatch hook must check the
  receiver's actual class chain: translator `NSTimer` methods apply
  only when no guest override intervenes (standard dispatch gives
  this if our IMPs are registered as the base class's methods — the
  runtime agent to confirm).
- **`tolerance`** is forwarded but unaudited: check host CF honours it
  for `CFRunLoopTimer` on the target OS version before claiming it.
  Open: does any corpus guest set tolerance ≠ 0 and measure firing
  jitter? If yes, fixture 11 (jitter bound) joins §11.
- **Open:** should `TL_CALLBACK_SENTINEL` be per-process or also
  serve guest signal-handler returns (agent 09 §7.5's restorer
  sentinel)? One sentinel mechanism, two frame kinds — unify in the
  interpreter loop change (§10 item 4) so a `ret` to either is
  classified by frame type, not address luck.
