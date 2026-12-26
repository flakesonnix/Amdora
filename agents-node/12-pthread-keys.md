# 12 — `pthread_key_create` / `setspecific` / `getspecific`: guest destructors must never reach host libpthread

**Verdict up front:**

- Today there is **no intercept** for `pthread_key_create`, `pthread_setspecific`,
  `pthread_getspecific`, or `pthread_key_delete` in `src/tl.c`. A guest call falls
  through `host_call_dispatch()` to the generic host-call path (tl.c:955–974) and
  invokes the **host x86_64** `pthread_key_create(&host_key, guest_destructor)` with
  an **arm64 guest code address** as the destructor. Host libpthread stores it and
  calls it natively (SysV, `rdi = value`) at host thread exit — executing arm64
  bytes as x86_64. That is a deferred crash (`SIGSEGV`/`SIGILL` on a wild PC),
  far from the cause, exactly the bug class `atexit`/`__cxa_atexit` already
  avoids by interception (tl.c:770, "never register guest fns with host").
- Fix: **Tier E emulation** (same tier as `atexit`, `pthread_once`, `qsort`
  comparators). TL owns a 512-entry guest key table and a per-guest-thread
  value array; **no guest key or destructor is ever passed to a host
  `pthread_key_*` function**. Destructors are drained by TL itself, via the
  existing nested-interpreter helper `run_guest_handler()` (tl.c:796), at the
  two exit points TL already controls: the `guest_thread_entry()` epilogue for
  secondary threads and the `exit`/return-from-`main` path for the main thread.
- The load-bearing prerequisite is a `_Thread_local ThreadCtx *tl_self_ctx`
  (set in `guest_thread_entry` and at main-thread setup). Setspecific/getspecific
  and the destructor drain must find the owning guest thread's value array in
  O(1) — including from inside a destructor running under the swapped
  `_Thread_local Cpu cpu` (tl.c:165) — not by scanning `g_threads`. This also
  fixes, as a side effect, the pre-existing race where `ctx->host` is stored
  only after the new host thread may already be running (tl.c:871–872).
- `pthread_exit` (tl.c:903) must be rewritten at the same time: its current
  direct host `pthread_exit()` skips the drain point, the guest-stack unmap,
  and detached-`ctx` free in the epilogue. It becomes an unwind to the
  `pc == 0` sentinel so control reaches the epilogue where keys are drained.

**Grounding in current code** (all `src/tl.c`): guest state is one
`static _Thread_local Cpu cpu` (l.165); secondary guest threads are real host
pthreads created by the `pthread_create` intercept (l.864–875) running
`guest_thread_entry()` (l.1883–1905) on a fresh 8 MiB guest stack with
`cpu.x[30] = 0` as the exit sentinel — `run_interp()` (l.990) breaks when
`pc == 0` (l.995); `ThreadCtx` (l.589–594) is `{host, guest_start, arg,
retval, detached, next}` on the `g_threads` list under `g_threads_lock`;
nested guest calls run through `run_guest_fn2()` (l.785–795), which saves the
whole `Cpu` by `memcpy`, zeroes it, points `sp` at a per-host-thread 8 MiB
handler stack (l.779–784), sets `pc = fn`, `x[30] = 0`, re-enters
`run_interp()`, then restores `Cpu`; `README.md` l.78 lists "TLS destructor
callbacks" as not yet supported. Darwin constants (host SDK
`usr/include/limits.h`, `sys/_pthread/_pthread_types.h`): `pthread_key_t` is
`unsigned long` (8 bytes), `PTHREAD_KEYS_MAX` is **512**,
`PTHREAD_DESTRUCTOR_ITERATIONS` is **4**. The guest is arm64 Darwin, so the
Darwin constants — not glibc's — are the contract.

---

## 1. Failure modes today (why "it seems to work" is a trap)

1. **Guest destructor registered with host (the crash).**
   `pthread_key_create(&k, guest_dtor)` reaches host libSystem verbatim
   through the generic path. The value stored is the guest VA (identity-mapped
   host VA pointing at arm64 bytes). Values that are plain data round-trip
   through host `pthread_setspecific`/`getspecific` and *appear* to work
   during the thread's life; the crash is deferred to host thread exit, in
   libpthread teardown, with no guest PC to report. If the "destructor"
   happens to decode as harmless x86, the failure is silent corruption instead.
2. **Guest-visible key numbers are host key numbers.** The guest receives a
   host `pthread_key_t` from the pool shared with host libSystem, libdispatch,
   Foundation (per-thread `CFRunLoop`/`NSThread` storage), and any host
   library. Guest-visible results become history-dependent (which keys host
   code took first), guest exhaustion (512) can be caused by host use, and a
   guest `pthread_key_delete` of "its" key is fine but its *number* may be
   recycled by the host for an unrelated host purpose while the guest still
   holds stale copies. Two namespaces in one pool is the bug, even with a
   `NULL` destructor.
3. **`pthread_exit` bypasses every TL epilogue.** The intercept at tl.c:903
   calls host `pthread_exit(retval)` directly from inside `host_call_dispatch`.
   The join value happens to survive (host `pthread_join` receives it), but
   the guest stack `munmap`, detached-`ctx` removal/free (l.1897–1903), and —
   after this change — the key drain never run. Any design that drains keys
   "at thread exit" must first reroute this path (§5.2).
4. **No main-thread drain point exists for keys.** Main-thread termination
   runs only `drain_atexit_filtered(0)` (l.856, l.2273). A main-thread key
   value with a guest destructor would need its own drain there (§5.3).

Non-goals, stated once: guest `_Thread_local` variables (Darwin TLV /
`__tlv_bootstrap`) and C++ `__cxa_thread_atexit` are **different mechanisms**
with their own agents (`40-cpp-initializers.md`); this note covers only the
POSIX/Darwin `pthread_key_*` surface. Host-side `__cxa_thread_atexit` and
host Foundation key use stay entirely host-side (§7).

## 2. Design: TL-owned key table + per-thread values

No host `pthread_key_*` call is made for a guest key, ever. The guest-visible
key is a TL slot index; the guest-visible value is an opaque 64-bit word
(guest VA or scalar — TL never dereferences it except to hand it to the
destructor as `x0`).

```c
#define TL_PTHREAD_KEYS_MAX   512   /* Darwin PTHREAD_KEYS_MAX */
#define TL_PTD_ITERATIONS       4   /* Darwin PTHREAD_DESTRUCTOR_ITERATIONS */

typedef struct {
    uint64_t dtor;      /* guest VA (PAC-stripped via strip_pac(), tl.c:190), 0 = NULL */
    uint32_t gen;       /* bumped on delete/recreate; invalidates stale values (§4)   */
    int      in_use;    /* under g_tl_keys_lock */
} TlKey;
static TlKey g_tl_keys[TL_PTHREAD_KEYS_MAX];
static pthread_mutex_t g_tl_keys_lock = PTHREAD_MUTEX_INITIALIZER;

/* Per-guest-thread values: grow ThreadCtx (tl.c:589) rather than a side map,
 * so lifetime, join, and detached-free already track ownership. */
typedef struct {
    uint64_t v;
    uint32_t gen;       /* generation of the key this value belongs to */
} TlKeyVal;             /* 512 * 16 = 8 KiB per guest thread, calloc'd */

    /* inside ThreadCtx: */
    TlKeyVal *key_vals; /* NULL until allocated (creator allocates, §5.1) */
    int       key_state;/* 0 = live, 1 = draining, 2 = drained */
```

Invariants:

- **Values are touched only by their owning host thread.** `setspecific`,
  `getspecific`, and the drain all execute on the guest thread's own host
  thread (1:1 mapping, tl.c:864–875), so `key_vals` needs no lock. The only
  cross-thread mutation is the generation bump in the global key table, which
  readers snapshot under `g_tl_keys_lock` before comparing (§4). Document the
  invariant at the `ThreadCtx` definition; violating it (e.g. a future pooled
  host thread serving two guest threads) requires revisiting this.
- **Never hold `g_tl_keys_lock` across a guest call.** A destructor may call
  `pthread_key_create/delete/setspecific` (re-entrancy is required by POSIX,
  §3). Snapshot `(dtor, gen)` under the lock, drop the lock, then run.
  Lock order when both are needed: `g_threads_lock` > `g_tl_keys_lock`;
  `key_vals` is lock-free by the invariant above.
- **Destructor classification happens at drain time, not create time** (§6):
  a stored `dtor` is classified as guest-code / host-import / unknown each
  time it is about to run. `pthread_key_create` itself accepts any word
  (POSIX constrains only the out-pointer), matching the host's permissiveness
  at registration while removing its crash at exit.
- The main thread gets a statically allocated `ThreadCtx g_main_ctx` whose
  `key_vals` is allocated before the first guest instruction (§5.3). It is
  never freed and never detached.

## 3. Semantics of the four entry points

All four are intercepted in `host_call_dispatch()` by `strcmp(name, …)`
immediately alongside the existing `pthread_create/join/detach/self/equal/exit`
block (tl.c:864–903), **before** the generic fallthrough, using the same
return convention as neighbours: write `cpu.x[0]`, set
`cpu.pc = strip_pac(cpu.x[30])`, return. Guest args are `cpu.x[0]`, `cpu.x[1]`;
the guest never sees host key numbers.

| Entry | Behaviour | Errors |
|---|---|---|
| `pthread_key_create(key_out, dtor)` | First-fit ascending free slot under `g_tl_keys_lock`; store `strip_pac(dtor)`; `wr_mem(key_out, slot, 8)` (Darwin `pthread_key_t` is `unsigned long`). | `key_out == 0` → `EINVAL`. No free slot → `EAGAIN`. |
| `pthread_key_delete(key)` | Mark slot free, drop destructor, bump `gen`. Does **not** run any destructor and does **not** clear other threads' arrays in place (§4). | Out of range / not in use → `EINVAL`. |
| `pthread_setspecific(key, value)` | Under snapshot of slot `(in_use, gen)`: `ctx->key_vals[key] = {value, gen}`. Storing `0` (`NULL`) suppresses the destructor for that slot, per POSIX. | Bad/dead key, or no current guest-thread context (§5.4) → `EINVAL` (+ `TL_TRACE_IMPORTS` diagnostic). |
| `pthread_getspecific(key)` | Return `key_vals[key].v` iff slot live and generations match, else `NULL`. No error return exists; an invalid key yields `NULL` rather than a crash. | — |

First-fit ascending is a deliberate choice: it makes delete-then-recreate
return the same number (matching typical host behaviour guests may
accidentally depend on) while §4's generation counter makes that reuse safe.

## 4. The delete/recreate stale-value hazard, and generations

POSIX: after `pthread_key_delete(k)`, other threads' values for `k` become
inaccessible and their destructors do not run; using `k` afterwards is
undefined. With first-fit slot reuse, a naive per-thread array resurrects a
dead thread's value for the *new* key in that slot — observable, deterministic
wrong behaviour for a guest that deletes, recreates, and reads before writing.

Fix with generations (sketch in §2): each slot carries `gen`, bumped on every
delete (and therefore on every recreate). Each per-thread cell records the
`gen` it was written under. `getspecific` returns the cell only if
`cell.gen == slot.gen` and the slot is live; the drain (§5.5) applies the same
test. A stale cell is indistinguishable from never-set. The alternative —
walking `g_threads` at delete time to clear the cell in every live ctx — is
rejected: it races with threads being freed on detach (§5.1), costs
O(threads) under a lock on a cold-but-synchronizing path for no benefit, and
still misses the main ctx unless special-cased. Generations are O(1), lock-light,
and cover the main thread for free.

Edge: `gen` wraparound after 2³² delete/recreate cycles of one slot is
accepted (same class of bound as host implementations).

## 5. Where destructors run: exit points and the `_Thread_local cpu` problem

### 5.1 Secondary threads: drain in the `guest_thread_entry` epilogue

`guest_thread_entry()` (tl.c:1883–1905) is the single choke point where a
secondary guest thread's life ends, however it got there (normal return to
the `LR = 0` sentinel, or the rewritten `pthread_exit`, §5.2). Reorder the
epilogue so the drain happens **after** `retval` is captured and **before**
the guest stack is unmapped and a detached ctx is freed:

```c
(void)run_interp();
ctx->retval = cpu.x[0];              /* capture FIRST (see §5.4) */
tl_drain_thread_keys(ctx);           /* NEW: guest stack + ctx still alive */
tl_self_ctx = NULL;
/* existing: detached bookkeeping under g_threads_lock, munmap(stk),
 * free(ctx) if detached, return (void*)ctx->retval;              */
```

Consequences that fall out for free:

- **Join ordering is correct.** The host thread does not return from
  `guest_thread_entry` until after the drain, so a guest `pthread_join`
  (tl.c:876–890, host-backed) cannot observe completion before destructors
  have run — POSIX ordering, with no extra synchronisation.
- **Detached threads** drain on their own thread before `free(ctx)`; a
  destructor that calls `pthread_detach(pthread_self())` merely sets the
  flag the epilogue is about to read — harmless at any point in the sequence.
- **Guest stack lifetime:** destructors run on the per-thread *handler stack*
  (§5.4), not the dying guest stack, but keeping the guest stack mapped
  through the drain costs nothing and matches host behaviour if a destructor
  (or a host callback it makes) touches a stack-derived pointer. The `munmap`
  stays after the drain.

Joinable-`ctx` lifetime note: today `ctx->host` is written by the creator
*after* `pthread_create` returns (tl.c:872), so a fast-starting thread can
run before its ctx is findable by scan. `tl_self_ctx` (set from the `arg`
pointer at entry, §5.4) removes that race for key operations; `pthread_join`'s
scan by `ctx->host` keeps its pre-existing race, out of scope here.

### 5.2 `pthread_exit`: unwind to the sentinel, never host-exit mid-dispatch

```c
if (!strcmp(name, "pthread_exit")) {
    uint64_t v = cpu.x[0];
    ThreadCtx *c = tl_cur_ctx();
    if (tl_nested_depth == 0 && c && c != &g_main_ctx) {
        c->retval = v; cpu.x[0] = v; cpu.pc = 0; return;
        /* run_interp() top-of-loop breaks (tl.c:995);
         * guest_thread_entry captures + drains + returns v to host join. */
    }
    if (c == &g_main_ctx && tl_nested_depth == 0) {
        tl_drain_thread_keys(&g_main_ctx);   /* no epilogue exists on main */
        pthread_exit((void *)(uintptr_t)v);  /* accept host main-thread semantics */
    }
    cpu.pc = 0; return;  /* nested inside run_guest_fn2: exit only this guest fn */
}
```

Rationale per case:

- **Ordinary secondary thread (depth 0):** setting `pc = 0` makes the
  interpreter loop break exactly as a normal return-to-sentinel does today,
  so both exit paths converge on the one epilogue in §5.1. The guest stack,
  ctx, and join value all flow through the existing bookkeeping.
- **Nested guest execution (depth > 0)** — a comparator, `atexit` handler,
  an IMP, or *another key destructor* calling `pthread_exit`: `pc = 0` exits
  only the innermost `run_interp()`; `run_guest_fn2` then restores the outer
  `Cpu` (tl.c:787–793) and the host caller resumes the outer guest frame.
  POSIX `pthread_exit` from inside a destructor is at best unspecified; our
  behaviour (the destructor invocation ends, the drain continues with the
  next key, the thread still exits at the epilogue with its key values
  drained) is the sane reading. Requires the depth counter (§5.4) — without
  it, a destructor calling `pthread_exit` would appear to "work" only by
  accident of the pc==0 break, and a `qsort` comparator calling it would
  silently abandon the sort.
- **Main thread (depth 0):** there is no epilogue to unwind to, and the host
  main thread cannot return. Drain main keys, then delegate to host
  `pthread_exit` and accept host semantics for the process (documented
  divergence; add a target-OS check to the test list in §8).

### 5.3 Main thread: a ctx, and two drain points

- Allocate `g_main_ctx.key_vals` and set `tl_self_ctx = &g_main_ctx` during
  main setup **before** initializers run (the `memset(&cpu, …)` at tl.c:2241,
  ahead of the initializer loop at l.2265). Initializers may create keys
  (C++ `thread_local` support in a guest runtime, Foundation-style caches);
  a NULL-ctx `setspecific` there must be impossible.
- **Normal return / `exit()`:** extend both existing drain sites —
  the `exit` intercept (l.854–858) and the post-`run_interp` site (l.2273) —
  to run, in order: `drain_atexit_filtered(0)`, then
  `tl_drain_thread_keys(&g_main_ctx)`, then the existing `fflush(NULL)` /
  return. Keys after atexit mirrors glibc's `__call_tls_dtors` placement in
  `__run_exit_handlers` and, practically, puts a destructor's `printf` output
  ahead of the final `fflush` rather than losing it in the `stdio` buffer.
  (If a future guest-profile audit shows Darwin ordering the other way for a
  specific pattern, this is a one-line swap — flag it in the harness, §8.)
- **`_exit`/`_Exit` (l.860): unchanged — no drain.** POSIX `_exit` runs
  neither atexit handlers nor key destructors; the current code is already
  correct and the test in §8 pins it.
- **`exit()` called from a secondary thread** is process termination: in the
  same intercept, drain the *calling* thread's keys after the atexit drain
  (`tl_drain_thread_keys(tl_cur_ctx())`) before `fflush`/`_exit`. Other
  threads' keys are abandoned with the process, as on a host.

### 5.4 Interaction with `_Thread_local cpu` and the nested interpreter

This is the part that makes or breaks the design. Facts: `cpu` is
`_Thread_local` (tl.c:165), so each host(=guest) thread already has its own;
`run_guest_fn2()` (l.785–795) saves/restores the *entire* `Cpu` around every
nested guest call and swaps `sp` to the handler stack; the drain will call
`run_guest_handler(dtor, value)` (l.796) — i.e. `run_guest_fn2(dtor, value, 0)`
— from inside `guest_thread_entry`, deep inside/interleaved with interpreter
invocations. Requirements:

1. **`tl_self_ctx` must live beside `cpu`, not inside it.** Add
   `static _Thread_local ThreadCtx *tl_self_ctx;` next to tl.c:165 (the
   `ThreadCtx` typedef at l.589 must move up or be forward-declared). It is
   set to the thread's ctx at `guest_thread_entry` entry (from `arg`, before
   `memset(&cpu, …)`) and for main at setup (§5.3); cleared after the drain.
   Key operations resolve the ctx as: `tl_cur_ctx()` = `tl_self_ctx` if set,
   else a `g_threads` scan by `pthread_self()`, else NULL. The scan fallback
   exists only for host threads running guest code without an established
   ctx (future IMP/GCD entry paths, §7); on NULL, `setspecific` returns
   `EINVAL` loudly and `getspecific` returns `NULL` — never an orphan,
   never-drained allocation.
2. **Do not swap `tl_self_ctx` inside `run_guest_fn2`.** A destructor runs
   *on the dying thread*; its `setspecific`/`getspecific` must hit the dying
   thread's `key_vals` even though `cpu` is zeroed and re-pointed at the
   handler stack. `run_guest_fn2` swaps `cpu` but leaves `tl_self_ctx`
   alone, which is exactly right for drains, `pthread_once` bodies (l.824),
   and `qsort` comparators (l.814). Conversely, when a *future* entry helper
   establishes guest execution on a foreign host thread, it — not
   `run_guest_fn2` — owns setting/restoring `tl_self_ctx` around the call,
   paired with its `cpu` handling. Stating this boundary now prevents the
   classic "setspecific operated on the pooled thread's phantom ctx" bug.
3. **Capture `retval` before draining** (§5.1): each
   `run_guest_handler` call zeroes and restores `cpu`, so after the drain
   `cpu.x[0]` is whatever the last save/restore left — the epilogue already
   reads `cpu.x[0]` into `ctx->retval` (l.1896); the drain must sit strictly
   after that read.
4. **Add a nesting counter:** `_Thread_local int tl_nested_depth`, incremented
   around the `run_interp()` call in `run_guest_fn2` (and around 2272's main
   call at depth 0). Consumed by the `pthread_exit` rules (§5.2) and useful
   to the signal/fault work: `run_interp` reinstalls `SIGSEGV`/`SIGBUS`
   handlers on every entry (l.992–993) and `g_fault_jb` is itself
   `_Thread_local` (l.52) — nested faults during a destructor currently land
   on the innermost `sigsetjmp` in `rd_mem`/`wr_mem` and `exit(139)`. That
   is **pre-existing** nested-interpreter behaviour (atexit drains have it
   today); keys neither worsen nor fix it, but §8 requires a crashing-
   destructor test so the failure stays loud and guest-PC-labelled.
5. **Handler stack vs guest stack:** destructors get the handler stack
   (consistent with atexit/`pthread_once`, tl.c:789). A destructor using
   `alloca`/VLAs or inspecting its frame sees that stack, not the dying
   thread's — accepted divergence, identical to today's atexit handlers.
   Bonus: the drain still works if the guest stack is corrupt or overflowed
   on the way out. `TL_MAX_STEPS` (l.48, l.1007) resets per `run_interp`
   invocation, so each destructor gets a fresh budget — a destructor that
   loops forever without a step cap hangs, as it would natively.

### 5.5 The drain algorithm

```c
static void tl_drain_thread_keys(ThreadCtx *ctx){
    if (!ctx || !ctx->key_vals || ctx->key_state != 0) return;
    ctx->key_state = 1;
    for (int pass = 0; pass < TL_PTD_ITERATIONS; pass++) {
        int any = 0;
        for (int k = 0; k < TL_PTHREAD_KEYS_MAX; k++) {
            uint64_t dtor; uint32_t gen;
            pthread_mutex_lock(&g_tl_keys_lock);
            dtor = g_tl_keys[k].in_use ? g_tl_keys[k].dtor : 0;
            gen  = g_tl_keys[k].gen;
            pthread_mutex_unlock(&g_tl_keys_lock);
            if (!dtor) continue;
            if (ctx->key_vals[k].gen != gen) continue;   /* stale or never set */
            uint64_t val = ctx->key_vals[k].v;
            if (!val) continue;
            ctx->key_vals[k].v = 0;        /* clear BEFORE the call (POSIX):  */
            any = 1;                       /* a reset during the call is      */
                                           /* re-served on the next pass      */
            tl_call_destructor(dtor, val); /* §6 classification; may re-enter */
                                           /* setspecific/create/delete freely */
        }
        if (!any) break;
    }
    /* Values still set after 4 passes are abandoned, as hosts do;
     * log under g_trace_imports rather than failing the exit. */
    ctx->key_state = 2;
}
```

Notes: ascending key order is deterministic and reproducible in tests (POSIX
leaves order unspecified; hosts differ). A destructor that re-sets its **own**
key is re-served next pass; one that sets a **higher** key is served later in
the *same* pass; one that sets a **lower** key waits for the next pass — all
bounded by the iteration cap, and `key_state` + the cleared-before-call rule
make self-pthread_exit (§5.2) and recursive drains safe. `g_tl_keys_lock` is
held only for the two-word snapshot — a destructor calling
`pthread_key_create` mid-drain takes fresh slots that later passes (cap
permitting) will visit, matching host behaviour closely enough.

## 6. Calling the destructor: guest code, host import, or unknown

A guest destructor word is usually a guest VA, but `pthread_key_create(&k,
free)` — keyed cleanup via an imported host function — is a real pattern and
must not be rejected or misrouted into the interpreter:

```c
static void tl_call_destructor(uint64_t dtor, uint64_t val){
    dtor = strip_pac(dtor);
    if (!dtor) return;
    if (in_regions(dtor, 1)) { run_guest_handler(dtor, val); return; }  /* nested interp */
    const char *nm = import_name_for_pc(dtor);                            /* tl.c:154 */
    if (nm) { (void)tl_host_call((void *)(uintptr_t)dtor, (long)val, 0,0,0,0,0, NULL, 0); return; }
    fprintf(stderr, "tl-run: pthread key destructor %#llx is neither guest code "
                    "nor a known host import; skipping (value %#llx)\n", …);
}
```

`free` as destructor works because guest heap pointers are identity-mapped
host `malloc` pointers today — the same assumption the whole host-call layer
already rests on. The unknown class (today: garbage pointer, future: IMP/
block trampolines owned by other agents) is **loudly skipped, never called**:
calling an unclassified word natively is the original crash. This is the
single classification hook other agents extend (register a trampoline
classifier) instead of forking this drain.

## 7. What this does not touch (namespace separation)

- **Host keys stay host.** Foundation/libdispatch/`__cxa_thread_atexit`
  running as host code keep using the host pool with host destructors called
  by host libpthread — correct, because those destructors are x86_64 host
  functions operating on host objects. TL's table is a *separate* namespace
  visible only to guest-imported `pthread_key_*` symbols. The two must never
  be bridged: do not implement guest `__cxa_thread_atexit` on guest keys, and
  do not route guest keys through a host key merely because a `NULL`-destructor
  host key would be crash-free (it would still leak host numbers, share the
  512 exhaustion pool, and need a shadow values array anyway — strictly more
  moving parts for zero gain).
- **Rejected alternative — one host shim key.** Allocating a single host key
  whose native x86 destructor trampoline drains all guest keys at host thread
  exit was considered and rejected: it runs the interpreter (allocation,
  `sigaction` reinstall, nested `run_interp`) inside libpthread teardown with
  locks possibly held, orders arbitrarily against other host destructors, and
  breaks when host threads running guest code exit without TL knowing (pooled
  IMP/GCD threads). TL already owns both guest exit choke points (§5.1, §5.3);
  drain there, in TL context, deterministically.
- **Cancellation** (`pthread_cancel`) has no intercept today; when it lands,
  its cleanup handler is one `tl_drain_thread_keys(tl_cur_ctx())` call —
  leaving the §5.5 `key_state` guard in place covers cancel-during-drain.
- **Fork** has no intercept in `tl.c` today; a future fork resets to §5.3's
  main ctx (fresh `key_vals` is *not* inherited — POSIX fork copies
  calling-thread values; flag for the fork agent, do not solve here).

## 8. Test plan (arm64 guests under `make test`, `TL_TRACE_IMPORTS=1`)

Each guest prints tagged lines; assert exact ordering/counts, not just
"no crash" — the historical failure mode is a crash *after* the last print.

1. **Basic:** main thread and one worker each `setspecific` distinct values;
   worker returns → its destructor prints its value **before** `main`'s
   `pthread_join` returns (join-ordering, §5.1); main's destructor runs at
   return-from-main (§5.3); each thread's `getspecific` is `NULL` for the
   other's key/value (isolation).
2. **`pthread_exit` path:** worker sets a value, calls `pthread_exit(7)` →
   destructor runs, `pthread_join` yields `7`, process exits cleanly
   (exercises §5.2 + epilogue, catches the old bypass).
3. **Reset-in-destructor:** destructor re-sets its key once (second pass
   serves the new value), then clears; and a variant that always re-sets →
   destructor invoked **exactly 4** times (`PTHREAD_DESTRUCTOR_ITERATIONS`),
   thread still exits. Per-destructor counter in guest memory.
4. **Suppression:** `setspecific(k, NULL)` before exit → no call.
   Key created with `NULL` destructor → no call, no crash.
5. **Delete/recreate:** delete a key whose value was set in a *still-live*
   second thread → no destructor at that thread's exit; recreate (first-fit
   reuses the slot) → that thread's `getspecific` is `NULL` until set (§4).
6. **Host-import destructor:** `pthread_key_create(&k, free)`; set a
   guest-`malloc`'d pointer; exit thread → no crash, and a following
   `malloc` in main reuses/footprints coherently (§6). Also pins that an
   *unknown* destructor word is skipped with the diagnostic, exit 0.
7. **Main-thread exits:** value set on main appears in the destructor on
   (a) return from `main`, (b) `exit(3)` — with `atexit` handlers ordered
   before it (§5.3) — and (c) is **absent** under `_exit(3)`.
8. **Stress/exhaustion:** 8 threads × distinct keys/values, all joined →
   each destructor exactly once with its own value (atomic guest counter ==
   8, values as a sorted set). 512 keys created OK, 513th → `EAGAIN`;
   delete one, create succeeds.
9. **Nested use:** a destructor that calls `pthread_getspecific` (sees its
   own cleared slot → `NULL`), `pthread_create`+`join` a short worker, and
   `pthread_exit` — all complete without deadlock or double-drain (§5.4/§5.5).
10. **Crashing destructor:** null-deref in a destructor → loud diagnostic
    naming the guest PC, exit 139; not a bare host crash, not a hang.
11. **Regressions:** existing `make test` guests (atexit/`pthread_once`/
    qsort-comparator paths share `run_guest_fn2`); a host-`__cxa_thread_atexit`
    C++ guest still destructs thread_locals natively (§7).
12. **Forbidden-call audit:** `TL_TRACE_IMPORTS=1` run shows the four
    `pthread_key_*` names intercepted (never reaching the generic host-call
    log line), and `grep pthread_key src/tl.c` shows no host `pthread_key_*`
    call site for guest keys.

## 9. Implementation checklist (all in `src/tl.c`; no new files)

1. Move/forward-declare `ThreadCtx` before l.165; add `_Thread_local ThreadCtx
   *tl_self_ctx` and `_Thread_local int tl_nested_depth` beside `cpu` (l.165);
   add `key_vals`/`key_state` to `ThreadCtx` (l.589); add `TlKey` table +
   `g_tl_keys_lock` near the atexit block (l.770) to reuse `run_guest_handler`.
2. `tl_cur_ctx()`, `tl_call_destructor()` (§6), `tl_drain_thread_keys()` (§5.5);
   bump `tl_nested_depth` inside `run_guest_fn2` (l.785).
3. Intercepts for the four names after the `pthread_exit` block (l.903);
   rewrite `pthread_exit` per §5.2.
4. `guest_thread_entry`: allocate `key_vals` (or lazily in first `setspecific`
   with `ENOMEM` on failure), set `tl_self_ctx = ctx` at entry, drain per §5.1
   before `munmap`/`free`.
5. Main: `static ThreadCtx g_main_ctx`; init before initializers (l.2241);
   drain at l.856 (`exit`) and l.2273 (return), after the atexit drain.
6. Tests per §8; `README.md` l.78 drop "TLS destructor callbacks" from
   "Not yet" only when §8.1–8.10 pass.
