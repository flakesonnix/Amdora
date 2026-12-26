# 12 — Autorelease pools: `_objc_autoreleasePoolPush` / `Pop`

**Verdict up front:**

- Guest `@autoreleasepool` blocks compile to exactly two imported calls —
  `_objc_autoreleasePoolPush()` on entry, `_objc_autoreleasePoolPop(token)`
  on every exit path. There is no other pool machinery in guest code. The
  whole job of this layer is to give those two symbols correct behaviour
  under Amdora's split object universe.
- **Base behaviour is host forwarding:** call the host's (x86_64, Intel)
  `libobjc.A.dylib` `_objc_autoreleasePoolPush/Pop` directly, on the
  current host thread. This is trivially ABI-safe (see §2) and is the only
  correct drain for objects the **host** created (host AppKit/Foundation
  factory methods, host return values, host event-loop temporaries).
- **Host forwarding alone is not sufficient** once guest-runtime objects
  exist: host `Pop` would send host `objc_release` to a guest object whose
  `isa` is meaningless to the host runtime. So the intercepted `Push`/`Pop`
  must manage a **composite token**: one host pool push + one TL-owned
  guest pool push, drained together, in an order that survives
  cross-domain `dealloc` callbacks (§4).
- **Pools are per-thread, and Amdora threads are 1:1:** a guest thread is
  a host pthread running the interpreter (`src/tl.c` `guest_thread_entry`,
  `pthread_create` interception in `host_call_dispatch`). The host pool
  stack libobjc keeps per host thread is therefore automatically the
  guest thread's host-domain pool. TL's guest-domain pool state must live
  in `_Thread_local` state reached from that same thread — never in a
  single global stack (§5).
- **Never leave the current accidental behaviour in place.** Today
  `resolve_symbol` (`src/tl.c:104`) falls back to `RTLD_DEFAULT` and then
  to `host_stub` returning 0. For these two symbols that means either an
  unowned token borrowed from whatever libobjc the embedding process
  loaded, or a stub token `0` whose `Pop` is a no-op — i.e. silently
  leaking every autoreleased host object. This is a must-fix interception
  (§8), not a cosmetic one.

Scope/assumptions: arm64 guest Mach-O interpreted in-process on an
x86_64 Intel host, per `README.md` and `src/tl.c`. Guest ObjC runtime
emulation and host-AppKit bridging are designed by sibling `agents-app`
documents; this document owns only the pool push/pop/autorelease routing
they both depend on.

---

## 1. What guest code actually calls

### 1.1 Source → codegen

```objc
int main(int argc, const char *argv[]) {
    @autoreleasepool {
        id obj = [Widget make];      // autoreleased factory return
        [obj doWork];
    }                                // obj released here
    return 0;
}
```

Clang (verified against arm64 output for both `-fobjc-arc` and
`-fno-objc-arc`; the pool calls are identical in both modes — ARC only
adds retain/release elision around them) emits:

```asm
@autoreleasepool {                       ; entry
    bl  _objc_autoreleasePoolPush        ; via __stubs/GOT, x0 := token
    str x0, [sp, #0x28]                  ; token saved in a stack slot
    ... body ...
}                                        ; normal exit
    ldr x0, [sp, #0x28]                  ; token back in x0
    bl  _objc_autoreleasePoolPop
```

Verified facts that the implementation may rely on:

- The binary imports exactly two undefined symbols:
  `_objc_autoreleasePoolPop` and `_objc_autoreleasePoolPush`
  (`nm -u`). After Amdora's leading-underscore strip in
  `resolve_symbol`, the dispatch names are `objc_autoreleasePoolPush` /
  `objc_autoreleasePoolPop`. Handle those stripped spellings; there is
  also a public alias spelling `objc_autoreleasePoolPush` in
  `<objc/runtime.h>` documentation, which is the same function.
- `Push` takes **no arguments** and returns an opaque `void *` token in
  `x0`. `Pop` takes the token in `x0` and returns nothing.
- The token is stored verbatim (stack slot, callee-saved register, or a
  spilled slot across calls — in the sample above `[sp,#0x28]` and
  `[x29,#-0x10]` for the nested block) and handed back unchanged. Guest
  code must not dereference it, do arithmetic on it, or compare it
  against anything except passing it to `Pop`. TL may therefore return
  a pointer to a TL-owned host-heap record (§4) — guest code only ever
  treats it as an opaque cookie.
- **Nested blocks are strictly LIFO:** inner token is pushed after and
  popped before the outer token. Sample output shows both pushes before
  either pop, inner pop first.
- **Exceptional exits pop too.** If the body throws, clang's cleanup
  landing pad calls the same `_objc_autoreleasePoolPop(token)` before
  unwinding continues. For TL this is free: the landing pad is guest
  code, interpreted like any other guest code, so the interceptor sees
  the `Pop` through the normal import-dispatch path (§2). No special
  unwind hook is needed — but see §7 for the `longjmp`/`pthread_exit`
  cases that bypass the landing pad.
- `return`/`break`/`continue` out of the block compile to the same
  `Pop` on the exit path. There is no "leaked scope" path in ordinary
  compiled code.

### 1.2 The token contract (native semantics TL must preserve)

1. Token is valid on exactly one thread: the thread that pushed it.
2. Tokens pop in LIFO order; popping a non-top or already-popped token
   is undefined behaviour natively (debug libobjc asserts). TL turns
   this into a loud diagnostic instead of a host crash (§4.3).
3. `Pop` sends `release` to every object autoreleased into that pool
   segment since the matching `Push` — and nothing older.
4. Autoreleasing with **no** pool pushed: native libobjc logs a warning
   and leaks the object (it is never released). TL must not crash; it
   may give the object a defined bottom pool (§4.4) but should warn once
   per thread so the divergence is visible.
5. `Push`/`Pop` are ordinary synchronous calls on the pushing thread.
   They are **not** async-signal-safe and must never be invoked from a
   signal handler or fault path.

### 1.3 The legacy class API

`[[NSAutoreleasePool alloc] init]` … `[pool drain]`/`release` is the
pre-`@autoreleasepool` spelling. Against **host** Foundation it creates
a genuine host pool; against a guest runtime it creates a guest pool.
§4.5 covers bridging it. Ordinary clang-generated
`@autoreleasepool` code never uses it.

---

## 2. Host behaviour: forwarding to host libobjc

### 2.1 Why these two functions are the easiest host calls in the layer

On the Intel host, the host slice of `/usr/lib/libobjc.A.dylib` is
x86_64 and is called natively. The signatures are the simplest possible
boundary case in the whole AppKit surface:

```c
void *_objc_autoreleasePoolPush(void);
void  _objc_autoreleasePoolPop(void *token);
```

No struct-by-value, no FP/vector args, no varargs, no hidden `sret`
pointer. A full AAPCS64→SysV marshal via `tl_host_call` would work, but
is unnecessary: `host_call_dispatch` already runs synchronously on the
host thread executing the interpreter (exactly like its direct host
`pthread_create` call at `src/tl.c:543`), so the interceptor can call
the host function pointers directly in C. Prefer the direct call —
fewer moving parts, and it guarantees the call happens on the right
host thread regardless of marshaling state.

Symbol availability on the host (verified on this machine): the
functions resolve from the canonical libobjc handle even though
`/usr/lib/libobjc.A.dylib` has no on-disk file on modern macOS — it is
served from the dyld shared cache:

```c
void *h = dlopen("/usr/lib/libobjc.A.dylib", RTLD_NOW);
void *(*host_push)(void) = dlsym(h, "_objc_autoreleasePoolPush");
void  (*host_pop)(void *) = dlsym(h, "_objc_autoreleasePoolPop");
```

Rules for resolving them:

- Resolve **only** from this explicit handle. Never `RTLD_DEFAULT`:
  the embedding TL process might have an unrelated/interposed libobjc,
  and borrowing its pool stack couples guest pools to host-process
  pool discipline nobody controls. (The generic `resolve_symbol`
  fallback at `src/tl.c:110` is correct for libc scalars, wrong here.)
- Load lazily on first `Push` (or first host-Object presence), cache
  the pair behind `pthread_once`, and fail **loudly** if either symbol
  is missing while host objects are in play. If no host object can
  exist yet, degrade to guest-pool-only (§4.2) with a trace line.
- Registration in the import table (so `import_name_for_pc`,
  `src/tl.c:121`, recognises the PC and routes to the interceptor
  instead of interpreting a host address) must use **sentinel**
  function addresses owned by TL, never the real host addresses:
  `resolve_symbol` returns `(void *)tl_pool_push_sentinel` /
  `tl_pool_pop_sentinel` for these names, `host_call_dispatch` matches
  on the name, and the sentinel bodies are never executed natively.
  This also covers a guest that takes the function's address or
  obtains it via the intercepted `dlsym` branch (`src/tl.c:576`): any
  indirect call still lands on the sentinel PC and is intercepted.

### 2.2 What host `Push`/`Pop` do with host objects

Host libobjc maintains a per-thread stack of pool pages. `Push`
returns an opaque token identifying the current top page/boundary;
every host `objc_autorelease` (invoked by `-autorelease` on a host
object, by `objc_autoreleaseReturnValue`, or internally by AppKit
factories) appends the object to the top page **of the current host
thread**. `Pop(token)` walks the entries above the token sending
`objc_release` (host `dealloc` runs natively, at host speed, calling
back into TL only if the deallocating object's callbacks do).

Consequences TL inherits for free, as long as every guest thread stays
pinned to one host thread (§5):

- Host AppKit/Foundation code that pushes and pops its **own** pools
  internally (per-event pools in the run loop, temporary pools inside
  factory methods) nests correctly above/below any TL-pushed pool,
  because it is all one LIFO stack on one thread.
- A host autoreleased object returned to guest code (e.g. an
  `NSString` from `+[NSString stringWithFormat:]`, an image, a URL)
  sits in whichever host pool was topmost **at the moment the host
  created it** — normally a pool AppKit pushed for the current event,
  or TL's composite-token pool if the factory ran inside a guest
  `@autoreleasepool` body. §3 is about not confusing the two.
- If TL never pushes a host pool and no framework has, host
  autoreleases leak with the native warning. The bottom-pool
  recommendation in §4.4 exists precisely to avoid depending on which
  framework happens to have pushed one.

### 2.3 Current v1 behaviour — to be replaced

Today neither runtime exists in TL, so a guest importing these symbols
gets whatever `resolve_symbol` finds first: a real host function via
`RTLD_DEFAULT` if libobjc happens to be loaded into the TL process
(token = genuine host token, guest `Pop` drains host pool — accidentally
correct for host-only objects), or `host_stub` (`src/tl.c:92`, returns
0; token `0`, `Pop` no-op) if not. Both are accidents of load order.
§8 replaces them with the explicit interception below; until then no
test result involving these symbols means anything.

---

## 3. Two object universes, one scope

A single guest `@autoreleasepool` body routinely touches both kinds of
object. Provenance — not the lexical scope — decides which pool an
autoreleased object belongs to:

| | Host-created object | Guest-created object |
|---|---|---|
| Created by | Host AppKit/Foundation/libobjc code executing natively (factory `+` methods, alloc/init bridged to host, `NSApplicationMain` internals) | Interpreted guest code: guest-runtime classes, guest alloc/init, guest factory methods |
| Storage | Host heap | Guest address space (guest regions / guest heap mapped by the loader) |
| `isa` | Host Class (x86_64 host runtime tables) | Guest Class (guest runtime tables / emulated runtime) |
| `-autorelease` runs | Host libobjc: appends to current **host** pool page on this host thread | Guest IMP / emulated runtime: must append to TL's **guest** pool on this guest thread |
| Released by drain via | Host `objc_release` → native `dealloc` | Guest `-release`/`-dealloc`, interpreted; may call back out to host bridged methods |
| Returned to guest as | Raw host pointer in `x0` (existing TL convention for host-call results) | Guest pointer already in guest space |

Failure modes if the domains are mixed:

- **Host `Pop` drains a guest object** → host `objc_release` reads the
  guest `isa` as a host Class pointer: garbage method list, refcount
  word scribbled on a guest heap object, crash deep inside libobjc far
  from the actual bug.
- **Guest drain releases a host object** → interpreted guest
  `-release` dispatch walks the host object's `isa` through the guest
  runtime's class tables: wrong IMP, wrong refcount location, same
  class of silent corruption.
- **Object appended to neither** (stub `Pop`, lost token) → leak that
  looks like steady memory growth in long-lived apps (notably a guest
  `main` whose `@autoreleasepool` wraps `NSApplicationMain`, §6).
- **Object appended to both** (double autorelease across the bridge)
  → over-release on the second drain.

### 3.1 Provenance is recorded, never sniffed

Do not classify objects at drain time by dereferencing `isa`, and do
not classify by address arithmetic alone. Classification happens
**once, at the moment the object crosses into autorelease**, at the
same boundary that already has to decide how to dispatch the message:

- Guest receiver, guest selector dispatch (`objc_msgSend` to a guest
  IMP, emulated guest runtime `-autorelease`): append to the TL guest
  pool. The guest runtime knows its own objects by construction.
- Host receiver, bridged dispatch (guest code messages a host object;
  the bridge translates to a native host call): `-autorelease` maps to
  host `objc_autorelease(obj)` — appended to the host pool by libobjc
  itself. Likewise host factory returns that arrive already
  autoreleased were appended by host code internally; TL records
  nothing and must not append them again.
- Proxy objects (the bridge's host-side stand-in for a guest object,
  or vice versa) are registered in the bridge's provenance table at
  creation with their domain and peer pointer. Autorelease routing
  consults the table entry, never the proxy's `isa`.

Address-range checks (`in_regions`, `src/tl.c:67`) are a useful
sanity assert in debug builds — a host-domain object inside guest
regions, or vice versa, means the bridge lost track — but they are
not the mechanism: host malloc can return addresses adjacent to guest
reservations, and proxies are host-allocated by design.

---

## 4. Design: the composite token

### 4.1 State

Per guest thread (storage rules in §5):

```c
typedef struct TlPoolToken {
    void *host_token;          /* NULL if host libobjc unavailable/unneeded */
    size_t guest_mark;         /* guest pool depth at Push */
    uint64_t seq;              /* monotonic, for traces */
    struct TlPoolState *owner; /* thread that pushed it */
} TlPoolToken;

typedef struct TlPoolState {
    TlPoolToken **tokens;      /* LIFO stack of live tokens */
    size_t depth, cap;
    id     *guest_entries;     /* guest-domain autoreleased objects */
    size_t  guest_count, guest_cap;
    int     warned_no_pool;
} TlPoolState;

_Thread_local TlPoolState *tl_pool_self;   /* NULL until first use */
```

The guest pool is deliberately boring: a growable array on the **host**
heap holding guest pointers. Guest code never sees the pages (unlike
libobjc's page-linked design, there is no guest-side consumer of the
page structure), so there is nothing to gain by placing them in guest
memory, and a host array keeps the drain loop entirely in TL except for
the per-object guest `-release` dispatch.

### 4.2 Push

```
ensure_pool_state()                       // §5.3 lazy init
token = malloc(sizeof *token);            // host heap, returned to guest as void*
token->owner = tl_pool_self;
token->guest_mark = tl_pool_self->guest_count;
token->seq = ++global_seq;
if (host libobjc loaded) token->host_token = host_push();
push token onto tl_pool_self->tokens;
return (void *)token;                     // -> cpu.x[0]
```

Order matters for one reason: `guest_mark` must be recorded before any
body code runs, and the host push must precede any host call the body
makes. Both happen inside the interceptor before returning to the
interpreter, so this is automatic.

### 4.3 Pop

```
token = incoming void*                      // cpu.x[0]
validate: token == tokens[depth-1] && token->owner == tl_pool_self
          else LOUD FAULT (§7) — do not drain anything
remove token from stack (mark popping)      // re-entrant pushes nest above
loop-until-stable:                          // cross-domain deallocs, §4.4
    drain_guest_segment(token->guest_mark)  // snapshot, truncate, release
    if (token->host_token) { host_pop(token->host_token); token->host_token = NULL; }
    else if (guest_count > token->guest_mark) {
        h = host_push(); drain_guest_segment(...); host_pop(h);
    }
    if (guest_count == token->guest_mark) break;
free(token)
```

`drain_guest_segment(mark)`:

1. Copy entries `[mark, guest_count)` to a temporary buffer, truncate
   `guest_count = mark` **before releasing anything**. Re-entrant
   autoreleases during a `dealloc` then append above the mark instead
   of corrupting the segment being drained; the loop in `Pop` picks
   them up.
2. Release the snapshot in reverse append order via the guest
   runtime's release path (interpreted `-release` IMP or bridged
   equivalent). Release order across domains is not contractual
   natively; within the guest segment reverse order matches the
   intuition that later-created temporaries die first.
3. Hold **no TL lock** across step 2: a guest `dealloc` re-enters the
   interpreter, may message host objects, and may itself push/pop
   pools. Per-thread state means no locking is needed at all (§5) —
   keep it that way; a global pool lock held across drain is a
   self-deadlock waiting for its first callback.

Validation policy: unknown token, double-pop, cross-thread pop, and
non-LIFO pop are all native-UB; in TL they are almost certainly TL or
bridge bugs, so print `guest_pc`, token seq, owner thread and expected
top token (under `TL_TRACE_IMPORTS`, always on fault) and exit 126
like other unsupported-instruction faults (§7). Never call the real
host `Pop` with an unvalidated token: host `Pop` trusts its argument
completely.

### 4.4 Cross-domain drains and the bottom pool

The loop in §4.3 exists because drains are not sealed:

- Guest `dealloc` (during guest drain) calls a host factory →
  host-autoreleased temporaries land in the still-open host segment →
  the subsequent host `Pop` in the same round drains them.
- Host `dealloc` (during host `Pop`, e.g. a host object whose cleanup
  calls a guest delegate) autoreleases guest objects → they land
  above `guest_mark` → the next loop round drains them, wrapped in a
  fresh host push/pop so any host temporaries they create are also
  collected. Rounds repeat until the guest segment is back at the
  mark; cap rounds generously (e.g. 64) and warn — a `dealloc` that
  autoreleases a fresh object every round is a guest retain cycle,
  not a TL bug to spin on.

**Bottom pool.** At thread-pool-state creation, TL pushes one
composite bottom token (seq 0, never handed to guest code) after the
`TlPoolState` exists. Effects:

- Host autoreleases outside any guest `@autoreleasepool` (plain C
  `main` calling a bridged factory, early AppKit startup) go to a
  defined pool instead of libobjc's no-pool leak path.
- Guest-domain autoreleases with no live token append above mark 0
  and drain at thread exit (§5.4) — warn once per thread
  (`warned_no_pool`), since native behaviour is warn-and-leak and TL
  is choosing drain-at-exit instead.
- The bottom host token is popped only in the thread-exit teardown,
  while the interpreter and guest stack are still valid.

### 4.5 `NSAutoreleasePool` class API

If guest code uses the class API against a **host** Foundation class,
`alloc/init` host-pushes and `drain` host-pops — guest objects
autoreleased in between would go to the guest pool and never be
drained by it. The bridge must therefore intercept
`NSAutoreleasePool` `alloc`/`init`/`drain`/`release` for host-class
receivers and substitute the composite push/pop, returning a
registered proxy whose token is the composite one. If guest code uses
the class API against a **guest** runtime class, the guest runtime's
own implementation already appends to the guest pool; TL must then
make sure its `Push`/`Pop` interceptors are not also invoked for the
same scope (they are not — class-API code paths do not call the C
functions in guest code). Document whichever side a given binary
takes; do not pop both.

---

## 5. Per-thread mapping: guest threads are host threads

### 5.1 The existing 1:1 mapping

TL already runs guest threads as real host pthreads — this is the
load-bearing fact for pools:

- `host_call_dispatch` intercepts `pthread_create` (`src/tl.c:536`):
  allocates a `ThreadCtx`, calls host `pthread_create` with
  `guest_thread_entry`, writes the **host** `pthread_t` back to the
  guest as its `pthread_t` value (`src/tl.c:545`). (Attr is ignored;
  host defaults are used — pools do not care.)
- `guest_thread_entry` (`src/tl.c:1504`) runs on that host pthread:
  mmaps a fresh 8 MiB guest stack, zeroes the `_Thread_local Cpu`,
  sets guest `pc`/`x0(arg)`/`x30=0`, calls `run_interp()`.
- The main guest thread is the TL process's main host thread running
  `run_interp()` from `run_mode`.
- `pthread_self` returns the host `pthread_t` (`src/tl.c:573`), and
  there is no guest-thread migration anywhere in the interpreter:
  a guest thread's entire execution — including every nested host
  call via `tl_host_call` — happens on one host pthread for its
  whole life.

Therefore **no pool state needs a thread map**. Host libobjc keys its
pool stack to the host pthread automatically; TL keys its guest pool
to `_Thread_local` state on the same pthread. The two are the same
thread by construction, and a token's `owner == tl_pool_self` check
(§4.3) is exactly "same guest thread".

Invariants this design depends on (assert, don't assume, if a future
scheduler changes them):

1. Interpreter entry for a guest thread happens once, on its host
   pthread, before the first guest instruction.
2. Host calls (including blocking ones like `NSApplicationMain` and
   host→guest delegate callbacks) never hop the guest thread to
   another host pthread mid-flight.
3. `run_interp` re-entrancy for host→guest callbacks happens on the
   **same** host thread (nested interpreter invocation below a host
   call). Pool pushes/pops then nest in call order — correct — but
   the callback design must save/restore the `_Thread_local Cpu`
   around the nested run; pool state needs no such save because
   nesting is its native mode.

### 5.2 Where state lives

- `_Thread_local TlPoolState *tl_pool_self` — set at interpreter entry
  for main and for each `guest_thread_entry`; cleared at thread exit
  teardown. Mirrors the existing `_Thread_local Cpu cpu` pattern
  (`src/tl.c:131`).
- Optionally also store the pointer in the existing `ThreadCtx`
  (`src/tl.c:523`) for teardown/diagnostics; never key pools by
  `ThreadCtx*` from guest-visible data — the token carries `owner`
  directly, and validation compares pointers, not guest values.

### 5.3 Lazy init for threads TL did not create

Host code may invoke guest code on a host thread with no
`guest_thread_entry` behind it: a future GCD/workqueue worker running
a guest block, a host callback delivered on a framework thread, a
signal-adjacent trampoline (pools are forbidden in signal handlers,
§1.2, but block execution is not a signal handler). Hence:

- Every pool entry point (`Push`, `Pop`, guest `-autorelease` routing,
  bridged `-autorelease`) begins with `ensure_pool_state()`: if
  `tl_pool_self == NULL`, allocate state and push the bottom token
  (§4.4) on the spot. Idempotent, lock-free (thread-local).
- Such threads get a bottom pool that drains only when TL next
  exercises a teardown hook for them; if none exists, guest-segment
  objects leak at process exit — acceptable, logged, and strictly
  better than a null deref or a global lock in the autorelease path.

### 5.4 Thread exit

In `guest_thread_entry`, after `run_interp()` returns and **before**
`munmap` of the guest stack and `free(ctx)` (`src/tl.c:1517`):

1. If live tokens remain above the bottom token, log each (seq,
   guest_mark) under `TL_TRACE_IMPORTS` — the guest exited a thread
   with pools open (e.g. `pthread_exit` from inside
   `@autoreleasepool`, §7). Drain them LIFO anyway: objects may still
   reference the about-to-be-unmapped guest stack in `dealloc`, so
   this is best-effort, but skipping it leaks host objects into a
   dying thread's pool pages.
2. Drain guest segment to mark 0, then pop the bottom host token.
   Do this while the interpreter is still usable — a `dealloc` may
   need to run interpreted guest code one last time.
3. `free` all pool arrays and `TlPoolState`; set `tl_pool_self = NULL`.

Detached threads take the identical path (`ctx->detached` only
changes who frees `ThreadCtx`). For the **main** thread, process exit
after guest `main` returns follows the same code if TL adds the
teardown call in `run_mode` — but note native semantics: objects in a
pool never popped by `_exit`-style termination simply die with the
process. Draining the main thread's bottom pool at exit is harmless
and keeps ASan/leak checkers quiet; popping tokens the guest already
popped is not (validation prevents it).

### 5.5 Broker/out-of-process variant (if AppKit moves to a helper)

If a future design runs host AppKit in a separate broker process
(cf. `agents/17-frameworks-gui.md` §6.3), host `Push`/`Pop` execute in
the broker on the broker thread corresponding 1:1 to this guest
thread, driven by IPC requests carrying the broker-issued token id.
TL's composite token then holds `{broker_token_id, guest_mark}` and
§4.3's algorithm is unchanged except `host_push/pop` become RPCs.
The invariant to preserve is the same: one broker thread per guest
thread, LIFO, same-thread pops. Do not let the broker multiplex
several guest threads onto one broker thread — that breaks host pool
nesting exactly as a thread hop would.

---

## 6. End-to-end: `@autoreleasepool` in guest `main`

The canonical macOS `main.m`:

```objc
int main(int argc, const char *argv[]) {
    @autoreleasepool {
        return NSApplicationMain(argc, argv);
    }
}
```

Trace under this design:

1. Interpreter starts guest `main` (or crt1 reaches it) on the main
   host thread. First guest instruction touching pools is the
   compiled `bl _objc_autoreleasePoolPush` via `__stubs` → GOT slot →
   sentinel address. `run_interp` matches the PC in the import table
   (`src/tl.c:635`) and dispatches by name to the interceptor.
2. `Push`: `ensure_pool_state()` (bottom token already pushed at
   interpreter entry, §4.4), composite token recorded with
   `guest_mark = 0` (typical), host token pushed on the main host
   thread. Token returned in `x0`, stored by guest code on its stack.
3. Guest calls `NSApplicationMain` — a host call. The interpreter is
   suspended below `tl_host_call` on the main host thread while the
   host run loop spins. AppKit pushes and pops **its own** per-event
   pools above TL's token; host temporaries from event handling drain
   per event, exactly as natively. Host objects AppKit retains for
   windows/documents are retained explicitly and unaffected.
4. AppKit calls guest delegate methods (mouse handling, `drawRect:`,
   actions) via host→guest trampolines on this same thread. Each
   callback either (a) runs inside a guest `@autoreleasepool` —
   composite push nesting above the AppKit event pool, pop before
   returning to AppKit, LIFO preserved — or (b) has no explicit pool,
   in which case guest autoreleases accumulate in TL's guest segment
   above the main token. Case (b) is the classic growth trap (it is
   also a real native bug pattern): suggest in callback-bridge design
   that the trampoline wraps guest delegate invocations lacking their
   own pool in a composite push/pop, mirroring what the run loop does
   for host code. That decision belongs to the callback document; the
   pool machinery here supports it with no changes.
5. `NSApplicationMain` returns (app quit). Guest code reloads the
   token, calls `Pop`: host segment drains host objects autoreleased
   directly into the main scope, guest segment drains guest objects
   (e.g. controllers created by guest `main` and never retained),
   cross-domain loop (§4.4) handles any `dealloc` that messages the
   other side. `main` returns the exit code; thread-exit teardown
   (§5.4) pops the bottom token.

Key point: step 3 works **because** the host call is synchronous on
the pinned host thread. If a future design moved the run loop to a
separate thread or hopped threads mid-`NSApplicationMain`, the guest
token on the main thread and AppKit's pools would diverge — treat
any such proposal as a pool-breaking change requiring §5.5's
corresponding-thread discipline in the broker.

---

## 7. Failure modes and diagnostics

| Case | Native behaviour | TL policy |
|---|---|---|
| Stub token `0` popped (pre-fix) | n/a | Eliminated by sentinel registration (§2.1); assert in debug if token is NULL |
| Double `Pop` / reuse after free | UB, often crash in libobjc | Token-stack validation fails → loud fault with seq/PC, exit 126. Keep freed tokens off the live stack so reuse is detectable; do not deref the incoming pointer beyond the comparison |
| `Pop` on wrong thread | UB (host token) / garbage (guest) | `owner != tl_pool_self` → same loud fault. Never forward a foreign token to host `Pop` |
| Non-LIFO `Pop` | UB/debug assert | Loud fault naming expected top seq vs. given seq |
| `Pop(token)` where token was pushed, then guest `longjmp`s out of the scope | Leaked pool; clang landing pad bypassed | Token remains on stack; next `Push`/`Pop` still LIFO-consistent, thread-exit teardown drains with a warning (§5.4). Flag in trace if depth at guest `main` return ≠ bottom |
| `pthread_exit` inside `@autoreleasepool` | Pool leaked; libobjc thread-exit cleanup may drain host side | TL teardown (§5.4) drains composite LIFO with per-token warning, before guest stack unmap |
| Exception unwind through pool | Landing pad pops (§1.1) | Works unchanged; add a test (§9) because it exercises interpreted landing pads + interceptor together |
| Autorelease, no pool | Warn + leak | Bottom pool collects it; warn once per thread (§4.4) |
| Host libobjc missing, host objects present | n/a | Fatal diagnostic naming the missing symbol — never silently degrade to guest-only draining for host objects (that is the §3 corruption case, delayed) |
| `dealloc` autoreleases forever | Native drain itself loops/misbehaves | Round cap in §4.4 loop + warning with the offending class if known |

All pool diagnostics go to stderr under the existing
`TL_TRACE_IMPORTS` gate for the routine push/pop lines (one line per
op: `tl-run: pool push seq=N tid=… depth=D hosttok=…` /
`pool pop seq=N drained_guest=G drained_host≈…`), and unconditionally
for faults. Counting drains per phase (guest entries released, host
token popped) makes leak regressions visible in tests (§9) without a
new environment variable.

---

## 8. Implementation checklist (in `src/tl.c` terms)

1. Sentinel addresses: `static void tl_pool_push_sentinel(void) {}` /
   `tl_pool_pop_sentinel(void)` — unique, never called. In
   `resolve_symbol`, before the libSystem/`RTLD_DEFAULT` attempts:
   if the stripped name is `objc_autoreleasePoolPush` /
   `objc_autoreleasePoolPop`, cache and return the sentinel. (Also
   match the `_objc_…` spelling defensively in case a caller passes
   through the `dlsym` interception unstripped.)
2. Host handles: `pthread_once`-loaded `dlopen("/usr/lib/libobjc.A.dylib")`,
   `dlsym` both `_objc_autoreleasePoolPush/Pop`; store typed pointers;
   NULL pair ⇒ guest-only mode + trace.
3. `_Thread_local TlPoolState *tl_pool_self` + `ensure_pool_state()`
   (allocates, pushes bottom composite token). Call it at
   `run_mode` interpreter entry and at the top of `guest_thread_entry`
   before `run_interp()`, and lazily at every pool entry point.
4. `host_call_dispatch`: add
   `if (!strcmp(name,"objc_autoreleasePoolPush")) { cpu.x[0] = (uint64_t)tl_pool_push(); cpu.pc = strip_pac(cpu.x[30]); return; }`
   and the `Pop` twin reading `cpu.x[0]` — placed with the existing
   `pthread_create` interceptions, before the variadic/generic
   `tl_host_call` path. Return via LR exactly as those branches do.
5. Guest-domain autorelease routing hook for the guest-runtime
   document: `tl_guest_autorelease(id)` = ensure state, append to
   `guest_entries` (warn-once if only bottom token live). Host-domain
   `-autorelease` on bridged receivers calls host `objc_autorelease`
   and never touches this hook (§3.1).
6. Thread-exit teardown in `guest_thread_entry` (§5.4) before
   `munmap(stk, …)`.
7. Traces/counters per §7; validation faults exit 126 with guest PC.

No interpreter, decoder, loader, or `tl_host_call` changes are needed:
the existing import-PC match (`src/tl.c:635`) is the entire hook.

---

## 9. Tests and acceptance

Fixtures (arm64 guests, run under `tl` like `tests-src/`):

1. **Host-only scope:** guest `main` wraps host factory calls
   (`+[NSString stringWithFormat:]` via the bridge, or a test-only
   host class) in `@autoreleasepool`; loop 10k iterations; assert
   host-side dealloc counter (test class) increments during the
   scope exit per iteration batch and memory/pool depth returns to
   baseline. Repeat with the scope removed from `main` — bottom pool
   collects, one warning, no leak growth across iterations that also
   drain at thread exit only (document expected accumulation).
2. **Guest-only scope:** guest-runtime test class with a `dealloc`
   counter; nested `@autoreleasepool` blocks; assert inner objects
   dealloc at inner pop, outer objects not before outer pop, none
   before their pop.
3. **Mixed scope:** body creates one host and one guest autoreleased
   object per iteration; host `dealloc` messages a guest delegate and
   guest `dealloc` calls a host method (cross-domain callbacks from
   §4.4); assert both counters reach exactly the creation count after
   the outer pop, with no object released twice.
4. **Per-thread isolation:** two guest threads (`pthread_create`
   path) each push/pop in a 1k-iteration loop creating guest objects
   tagged by thread; assert no cross-drain (dealloc tags match the
   popping thread), then join. Include a deliberate cross-thread
   `Pop` in a negative fixture expecting exit 126 + diagnostic.
5. **Exception through a pool:** guest `@try/@catch` raising inside
   `@autoreleasepool`; assert pool drained (counters) and catch runs.
6. **`NSApplicationMain`-shape test:** guest `main` does
   `@autoreleasepool { return host_stub_runloop(); }` where the stub
   pushes/pops its own pool per simulated event and calls back into a
   guest delegate with its own pool; assert LIFO integrity (no
   validation faults) and full drain at return.
7. **Thread exit with open pool:** guest thread calls
   `pthread_exit` inside `@autoreleasepool`; assert teardown warning
   printed, process continues, joined cleanly.
8. **Token abuse (negative):** hand guest code a double-pop and a
   fabricated token via a test shim; expect loud 126s, never a host
   libobjc crash.

Acceptance bar: fixtures 1–7 pass with `TL_TRACE_IMPORTS=1` showing
matched push/pop seq pairs per thread and zero depth growth across
loop iterations; fixture 8 fails loudly in TL, not in libobjc.

---

## 10. Open questions for sibling documents

- Callback trampolines: wrap guest delegate bodies lacking a pool in
  a composite push/pop (§6 step 4)? Recommended yes for run-loop
  callbacks, no for arbitrary host-initiated calls — callback doc to
  enumerate which entry points.
- Guest runtime `-autorelease` fast path (`objc_autorelease` C entry
  in guest libobjc code, `retainAutoreleasedReturnValue` elision):
  routing is defined here (§3.1); the guest-runtime document owns
  recognising those calls in guest code.
- Weak/`__weak` zeroing interacts with drain order (a weak ref must
  zero when the object is released by a pool pop, in either domain):
  the memory-management document must register pool-released objects
  with the same weak table it uses for explicit releases — pool drain
  is just another release path, but it is the one that runs during
  another object's `dealloc`.
- If threads ever become migratable or GCD workers run guest blocks,
  §5.3 lazy init covers correctness of state creation; whether a
  guest pool may legally span a work item's lifetime is GCD's
  contract to state, not pools'.
