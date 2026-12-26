# 37 — GCD under tl: `dispatch_async` via block proxies, and the two main-queue pumping modes

| | |
|---|---|
| Agent | 37/50 — GCD/main-queue implementation spec |
| Owns | Turning `agents-app/23-gcd.md` from analysis into an implementable design: the `host_call_dispatch()` interception set, the guest-block **proxy** that makes `dispatch_async/sync/after/once` safe to hand to host libdispatch, the trampoline that interprets guest blocks on libdispatch/Main threads, and the main-queue ownership fork (tl-owned sentinel vs host singleton) with its pumping rules. |
| Inputs | `agents-app/23-gcd.md` (hazard analysis §2, pump state machine §3, proxy/trampoline §4.2–4.3, `dispatch_main` §4.4, mode fork §4.5, guards §4.6, timers §5, tiers/phasing §6, fixtures §7, risks §8), `agents-app/22-blocks.md` (guest heap materialisation §5, host-mirror construction §6, `_f`-transport preference §9.2 — this spec adopts 22's block storage and 23's queue/pump model, see §4.1), `agents-app/19-eventloop.md` §6 (host `[NSApp run]` pump topology), `src/tl.c` today: `resolve_symbol()`, `host_call_dispatch()`, `run_interp()`, `run_guest_fn2()`, `guest_thread_entry()`, `_Thread_local Cpu cpu` |
| Output | This design. No code in this document's diff. Work items GC1–GC9 (§9) and gates G1–G8 (§10) are the acceptance criteria. |

**Decision in one paragraph:** never forward a guest block to host
libdispatch. For every block-taking `dispatch_*` call, `tl` snapshots the
guest block into a refcounted **proxy record** and submits a host-side
plain-function trampoline (`dispatch_async_f(q, proxy, tl_block_f_invoke)`)
to **host libdispatch**, which owns global/custom queues, worker threads,
QoS, barriers and worker-side `dispatch_after` timers exactly as natively.
The trampoline is ordinary x86_64 C that enters the interpreter on
*whatever thread libdispatch chose* (fresh worker, the calling thread for
same-thread `dispatch_sync`, or host main inside a pump) and runs the
guest block's snapshot `invoke` to its sentinel return (§5). The **main
queue** is the one queue host libdispatch may not silently own, because
main-queue execution is defined by *when the guest main thread pumps*:
mode **A** (`tl`-owned sentinel queue + `tl` pump loop + `tl` timer wheel,
§6.2) is the phase-1 headless implementation, testable today with no host
framework; mode **B** (host singleton queue, pumped by host
`dispatch_main()`/`CFRunLoop`/`[NSApp run]`, §6.3) is the target topology
once a host broker exists. The mode is chosen once, before guest `main`
runs, and never mixed or flipped mid-process. `dispatch_main()` is
intercepted by name and never returns, in both modes (§6.4).

---

## 1. Current state, and why Phase 0 cannot wait

Verified in `src/tl.c` at writing (cite by name; line numbers drift):

- **No `dispatch_*` intercept exists.** `host_call_dispatch()` special-cases
  `pthread_create/join/detach/self/equal/exit`, `pthread_once`, `qsort`,
  `dlsym`, … but not one `dispatch_*` symbol. Every GCD import therefore
  takes the generic path: `resolve_symbol()` `dlsym`s the host function
  from `/usr/lib/libSystem.B.dylib` and `tl_host_call()` invokes it with
  guest arguments verbatim.
- **That is a live crash, not a missing feature** (23 §2): host
  `dispatch_async` handed a guest arm64 block pointer will `_Block_copy`
  it at enqueue (invoking the guest arm64 copy helper as x86_64 if
  `BLOCK_HAS_COPY_DISPOSE` is set) and later call the guest `invoke`
  pointer from a libdispatch worker — arm64 bytes executed at the wrong
  width, host crash, no guest PC.
- **The interpreter entry points a trampoline needs exist but are not
  concurrency-safe.** `run_guest_fn2(fn, a0, a1)` (used by `qsort`
  comparators, `pthread_once`, `atexit`) saves/restores the whole
  `_Thread_local Cpu` wholesale — the right shape — but runs every guest
  callback on **one shared `g_handler_stack`**. Two GCD blocks on two
  libdispatch workers (or a block re-entering during a copy helper) would
  corrupt each other's guest stack. GCD needs its own pooled stacks (§5.2).
  `guest_thread_entry()` (the `pthread_create` substrate) is the correct
  template: fresh 8 MiB guest stack + guard page, zeroed `Cpu`,
  `x30 = 0` return sentinel, `run_interp()`.
- **`pthread_exit` currently forwards to host `pthread_exit`** inside
  `host_call_dispatch()`. From a libdispatch pool thread — or host main
  inside a pump — that kills a thread the host owns permanently (§5.4).
- Scalar GCD already works by accident and must keep working: queue
  handles are opaque pointers round-tripping through guest memory in this
  same-address-space design, so `dispatch_get_global_queue`,
  `dispatch_queue_create`, `dispatch_time/walltime`, semaphore ops are
  safe to forward unchanged (§8).

Phase 0 (§8) therefore lands **before** any feature work: a deny/wrap list
in `resolve_symbol()` so no block-taking symbol can ever bind to the raw
host function through the generic path. Until the proxy exists, those
symbols resolve to `tl` stubs that fail loudly (`tl: dispatch_async
unsupported (phase 0)`, exit 126 class) instead of crashing inside
libdispatch with arm64 bytes.

## 2. The contract being implemented (from 23 §1, condensed)

- Global/custom queues: host-owned. Serial queues are FIFO + mutually
  exclusive; concurrent queues run blocks in parallel on pool threads.
  `dispatch_async` copies the block and returns; `dispatch_sync` blocks
  until done (happens-before). `dispatch_once` runs its block exactly once
  per zero-initialised token.
- Main queue: a **singleton serial** queue whose blocks run **only on the
  process main thread**, only while main is *pumping* — inside
  `dispatch_main()`, inside `CFRunLoopRun` (what `NSApplicationMain`
  spins up), or inside a `tl`-emulated pump standing in for one of those.
  A main thread interpreting straight-line code, spinning, or blocked in
  `read()`/`pthread_join()` executes **no** main blocks and no
  `dispatch_after(main, …)` timers, however overdue. That is native
  semantics; `tl` must reproduce it, not "helpfully" pump elsewhere (§6.1).
- `dispatch_after` deadlines are **floors**: never fire early; may fire
  late (coalescing, pool saturation, unpumped main). Expiry *enqueues*;
  the target queue decides when the block runs — two separate delays for
  the main queue.
- No drain on exit: pending main blocks/timers are discarded at
  `exit()`/return from `main`.

## 3. Interception shape

Extend the existing name-keyed pattern at the top of `host_call_dispatch()`
(before the generic path, keyed on the import name `run_interp()` already
resolved). Helpers live in the new GCD unit (§9, GC1); each sets
`cpu.x[0]` and `cpu.pc = strip_pac(cpu.x[30])` and returns — except
`dispatch_main`, which never returns:

```c
if (!strcmp(name,"dispatch_async"))  { tl_dispatch_async(cpu.x[0], cpu.x[1]); return; }
if (!strcmp(name,"dispatch_sync"))   { tl_dispatch_sync(cpu.x[0], cpu.x[1]); return; }
if (!strcmp(name,"dispatch_after"))  { tl_dispatch_after(cpu.x[0], cpu.x[1], cpu.x[2]); return; }
if (!strcmp(name,"dispatch_once"))   { tl_dispatch_once(cpu.x[0], cpu.x[1]); return; }
if (!strcmp(name,"dispatch_async_f")){ tl_dispatch_async_f(cpu.x[0], cpu.x[1], cpu.x[2]); return; }
if (!strcmp(name,"dispatch_sync_f")) { tl_dispatch_sync_f(cpu.x[0], cpu.x[1], cpu.x[2]); return; }
if (!strcmp(name,"dispatch_after_f")){ tl_dispatch_after_f(cpu.x[0], cpu.x[1], cpu.x[2]); return; }
if (!strcmp(name,"dispatch_once_f")) { tl_dispatch_once_f(cpu.x[0], cpu.x[1]); return; }
if (!strcmp(name,"dispatch_main"))   { tl_dispatch_main(); }              /* never returns */
if (!strcmp(name,"dispatch_get_main_queue")) { cpu.x[0] = tl_main_queue_handle(); cpu.pc = strip_pac(cpu.x[30]); return; }
if (!strcmp(name,"dispatch_get_current_queue")) { cpu.x[0] = tl_current_queue(); cpu.pc = strip_pac(cpu.x[30]); return; }
```

Two rules make this safe:

1. **Resolution-time sealing (GC1).** `resolve_symbol()` consults a static
   tier table (§8) *before* `dlsym`: Wrap/Emulate symbols never return the
   raw host address (the generic path and `import_name_for_pc()` key off
   that address, so a raw binding silently bypasses the intercept);
   Phase-0-denied symbols return a loud-fail stub. Scalar Forward symbols
   are untouched. `dlsym` from guest code goes through the same table
   (`resolve_symbol` is already the single choke point).
2. **Every queue-taking wrapper branches on `tl_is_main_queue(q)` first**
   (§6.5): the sentinel handle must never reach a host API, and in mode B
   the sentinel *is* the host handle, so the check is mode-aware, not
   pointer-value-only folklore.

Guest `_f` calls (`dispatch_async_f(q, ctx, guest_fn)`) need no snapshot —
there is no block — but the plain guest function pointer still cannot be
handed to host libdispatch as a host function. §4.3 wraps it in the same
proxy record with `invoke = guest_fn`, `arg0 = ctx`, and submits
`tl_block_f_invoke`. One trampoline serves both shapes.

## 4. The proxy: from guest block to host-submittable work

### 4.1 Transport decision: `_f` to the host, guest block storage from 22

23 §4.2 sketches a host *block* literal (global `isa`, capture = proxy)
as the transport; 22 §9.2 recommends the `_f` twin wherever one exists.
Every GCD submission API has an `_f` twin on the target SDK
(`dispatch_async_f`, `dispatch_sync_f`, `dispatch_after_f`,
`dispatch_once_f`, `dispatch_apply_f`, `dispatch_barrier_*_f`,
`dispatch_group_async_f/notify_f` — verified against the SDK headers),
so GCD uses transport **`dispatch_*_f(host_queue, proxy, tl_block_f_invoke)`**:
no forged host block, no host refcount encoding to get wrong, the proxy
record is an ordinary heap struct whose lifetime `tl` controls explicitly
(the `_f` context pointer is *not* retained/copied by libdispatch — §4.4
ownership). The generic fake-host-block mirror of 22 §6 remains required
only for block-only (non-GCD) APIs later; both share the storage and
trampoline below.

For storage, this spec adopts 22 §5 as the canonical end state (a stable
**guest heap block** materialised by emulating `_Block_copy`, copy/dispose
helpers run in the interpreter) and 23 §4.2's cheaper byte snapshot as the
phase-1 subset (§4.2). The proxy carries whichever pointer the trampoline
must pass as `x0`; the trampoline does not care which phase produced it.

### 4.2 Proxy record and snapshot algorithm

```c
typedef struct TlBlock {
    _Atomic int  refs;        /* tl ownership; see §4.4 claim protocol   */
    _Atomic int  claimed;     /* exactly-once finalise gate (§4.4)       */
    _Atomic int  ran;         /* trampoline entered (dispatch_once)      */
    uint64_t     invoke;      /* guest entry pc (PAC-stripped)           */
    uint64_t     block_for_x0;/* snapshot (phase 1) or guest heap block  */
    uint64_t     orig_block;  /* guest address as passed in — diagnostics */
    uint64_t     arg0;        /* _f transport only: guest ctx → x0       */
    int          is_f;        /* 1 = guest fn+ctx, 0 = guest block       */
    int          has_dispose; /* guest dispose helper must run at end    */
    uint64_t     queue_tag;   /* guest-visible queue handle (§5.3)       */
    /* phase 2 (22 §5): TlGuestBlockRef *guest_ref; snapshot freed instead */
} TlBlock;
```

`tl_block_proxy_from_guest(guest_ptr)` (block form):

1. **Validate structurally** (22 §6.1): header + `descriptor->size` bytes
   inside registered guest regions, `invoke` in executable guest region,
   descriptor readable, size sane (≥32, ≤16 MiB). Reads must be
   *probing* reads (`tl_mem_probe_read64`-style, recovering via the fault
   pad) — today's `rd_mem` is fatal-only and cannot touch untrusted guest
   pointers. Failure at a catalogued API = loud fatal naming the API and
   the guest PCs; never a host call.
2. **Global block** (`BLOCK_IS_GLOBAL` / `_NSConcreteGlobalBlock`):
   immutable, no captures to copy. `block_for_x0 = guest_ptr`, no dispose.
3. **Heap block** (`BLOCK_NEEDS_FREE`, already `_Block_copy`'d by guest
   code): `block_for_x0 = guest_ptr`; the proxy's one guest reference is
   honoured by the `_Block_release` intercept (22 §5.4 — guest release
   must not free a block a live proxy points at; the intercept decrements
   the tl hold first). Phase 1: heap blocks with `HAS_COPY_DISPOSE` fail
   loudly (below); without it, no helper ever needs to run.
4. **Stack block**: `malloc(size)` + `memcpy` the full `size` bytes into
   tl-owned memory *now* (the caller's frame dies before an async block
   runs — referencing the original address is the classic bug 23 §2/22 §2
   warn about). `block_for_x0 = snapshot`.
5. **`HAS_COPY_DISPOSE` gate (phase 1):** any stack/heap block whose flags
   set `BLOCK_HAS_COPY_DISPOSE` (i.e. it captures `__block` variables,
   ObjC objects, or nested blocks — common real-world GCD) **fails loudly**
   naming block address/flags/invoke, exit 126 class. This is a deliberate
   incomplete subset, not a silent degradation: phase 1 supports global
   blocks and by-value-only captures, which covers the CLI fixtures (§10
   G1–G6). Phase 2 (GC6) replaces step 4 with 22 §5.1's guest-heap
   materialisation: run the guest copy helper in the interpreter at
   enqueue (nested entry, §5.1 — it is already inside this very
   `dispatch_async` host call), `_Block_object_assign` intercepted
   (BYREF → move box to guest heap; BLOCK → recurse; OBJECT → guest retain
   in the v2 ObjC world, passthrough-logged in v1), and the mirror-discarded
   dispose pairing of 22 §5.4.
6. Record `queue_tag` from the submitting call (§5.3) before submission.

**`_Block_copy`/`_Block_release` intercepts (GC2, prerequisite-class):**
guest imports of these names must be emulated (22 §4.2/§5), never blind
forwarded — blind forwarding corrupts guest heap blocks even with no GCD
involved. Detection: pointer in guest regions **and** structural parse
succeeds (22 §6.1); host proxy pointers never reach guest code, so no
host-block case exists here. Phase 1 may implement these minimally
(snapshot/bump semantics for no-copy-helper blocks, loud failure otherwise)
but must implement *something* non-corrupting before G1.

### 4.3 `_f` guest functions

`tl_block_proxy_from_fn(guest_fn, ctx)`: validate `guest_fn` is in a guest
executable region (PAC-stripped), `is_f = 1`, `arg0 = ctx` verbatim
(identity-mapped memory — ctx points at guest structs the guest fn will
interpret). A guest passing a *host* fn pointer here is a guest ABI bug;
native behaviour is equally broken, no special handling.

### 4.4 Ownership: who frees the proxy, exactly once

The `_f` context is not retained by libdispatch, so `tl` owns the proxy
from creation until the trampoline finishes — the trampoline *consumes*
the submission reference:

| Submission | Finaliser |
|---|---|
| `dispatch_async_f` / `after_f` / `group_async/notify_f` (host queue) | Trampoline: after guest dispose (phase 2) / snapshot free, `tl_block_finalise(proxy)` claims via `claimed` CAS, frees. |
| `dispatch_sync_f` (host queue) | Same — trampoline runs before the host call returns (possibly on the calling thread, §5.1 nested case); wrapper must not touch the proxy after the host call. |
| `dispatch_once_f` | Trampoline finalises **if run**. If the token was already done, the host fn never runs and the wrapper finalises after the host call returns. Gate: wrapper checks `ran` under the same claim CAS — exactly one finalise either way. Never-invoked blocks still owe guest dispose in phase 2 (copy ran, so dispose must — 22 §6.4). |
| Main queue, mode A (§6.2) | Pump loop dequeue → trampoline-entry → finalise (same code path; the queue node *is* the proxy reference). |
| Process exit with work pending | Leaked, like host mallocs at `exit`. No drain (23 §1.2). |

Error paths in wrappers pair visibly: if proxy creation succeeds but a
later step fails before submission, finalise immediately — a leaked guest
heap block per failed call is a slow leak in a long-running guest, and the
dispose-pairing invariant (22 §5.4) is easiest to keep when every path
shows its pairing.

## 5. The trampoline: interpreting a guest block on a host-chosen thread

`tl_block_f_invoke(TlBlock *p)` is plain x86_64 C. libdispatch calls it on
a pool worker (custom/global queues), on the *calling* thread
(`dispatch_sync` same-thread optimisation — always except main-targeted
queues), or on host main inside a pump (mode B). One entry routine,
`tl_enter_guest_block(p)`, handles all three:

### 5.1 Entry classification and context save/restore

Keyed by a `_Thread_local TlExecCtx *tl_current_exec` (set by
`guest_thread_entry` and main setup; NULL on a fresh libdispatch worker):

- **Fresh thread** (no exec ctx — pool worker): register a transient
  per-invocation guest-thread context mirroring `guest_thread_entry`
  (identity for `pthread_self`/`errno` purposes, §5.3), zero `Cpu`.
- **Nested** (exec ctx present — sync-on-calling-thread, a main block
  inside a host pump, a copy helper inside `dispatch_async`): save the
  whole `Cpu` struct by `memcpy` (plus `g_cur_pc`/step-budget/fault side
  state), run, restore byte-for-byte. Field-by-field restore will
  eventually miss a register; wholesale copy is the discipline
  `run_guest_fn2` already demonstrates. Track nesting depth + in-block
  flag; cap depth (22 §4.3: 16) with a loud diagnostic — block →
  runloop → block recursion must fail observably, not exhaust the host
  stack.
- **Never** reuse `run_guest_fn2`'s single shared handler stack here:
  GCD blocks run concurrently. Lease a guest stack from a **pool**
  (§5.2) per invocation instead.

Setup: `pc = invoke`, `x0 = is_f ? arg0 : block_for_x0`, `x29 = 0`,
`x30 = 0` (the `run_interp` return sentinel), `sp` = pooled stack top
16-aligned minus frame reserve, all other regs 0. Run `run_interp()`
until `pc == 0`.

Return/epilogue: capture `run_interp`'s return code *before* restore.
124/126/139 from inside a block is a `tl` fault, not a guest result —
print `tl: guest block invoke@<pc> queue=<tag> rc=<n>` and exit the
process with that code (loud and attributable; swallowing it as block
success would hang waiters forever, and converting it to a fake guest
error would disguise interpreter gaps as application behaviour).
Restore nested `Cpu` if any; return the stack to the pool; run guest
dispose if phase 2 and `has_dispose`; finalise the proxy (§4.4); return
to libdispatch. The trampoline must distinguish nested vs fresh by the
exec-ctx flag, never by guessing from the queue (23 §3.4).

### 5.2 Guest stack pool

Per-invocation `mmap` is unacceptable at GCD block rates (guest threads
are created rarely; blocks are not). Pool: free-list of 8 MiB + guard-page
regions (same construction as `guest_thread_entry`: `mmap` +
`mprotect` bottom page `PROT_NONE` + `add_region`), leased per trampoline
entry, returned at exit, mutex-protected free-list, grown on demand,
process-lifetime (pool threads come and go; freeing a stack under a dying
worker is a v2 concern — log pool growth under `TL_TRACE_IMPORTS`).
Region-table pressure: every pooled stack is a registered region and
`add_region` historically did not remove — GC3 must confirm region removal
or one-arena registration (22 §4.3 prerequisite) before the pool ships.

Host-stack caution (23 §8): interpreted guest frames are host-stack-hungry
(the interpreter loop recurses per guest call), and libdispatch workers
have modest host stacks. A deeply recursive guest block can blow the
*host* worker stack even with a correct 8 MiB guest stack. GC3 measures
with a recursive-block fixture; if it bites, run `run_interp` on an
alternate host stack for trampoline entries — documented depth limit is
the fallback, silent overflow is not an option.

### 5.3 Guest-visible identity inside blocks

Inside a trampoline-entered block, guest code must observe (23 §4.7):

- **Main-queue blocks:** `pthread_main_np()` true,
  `pthread_self()` = guest main thread. Both hold naturally: main blocks
  run on the host main thread, whose `pthread_self` is the same value
  guest main's forwarded `pthread_self` returned.
- **Worker blocks:** a distinct identity stable for the block. Phase 1
  keeps today's forwarded host `pthread_self()` (the pool thread) — pool
  reuse across blocks mirrors libdispatch, but TLS/`errno` cells keyed by
  host thread can leak between unrelated blocks reusing a worker. Recorded
  limitation; the transient-context registration in §5.1 is where the
  11/12 guest-TLS model plugs in, and G-gates must not assert per-block
  TLS isolation until it does.
- **`dispatch_get_current_queue()`:** intercept returns the proxy's
  `queue_tag` (the handle the guest named at submission) from a
  `_Thread_local` set by trampoline entry and cleared at exit — in mode A
  there is no host queue to ask; in mode B asking host libdispatch would
  return a host queue the guest may also hold, but uniform synthesis is
  simpler and always correct-by-construction. Outside any block: forward
  to host (deprecated API, still linked).
- **`errno`:** sync at trampoline entry/exit exactly as at host-call
  boundaries (guest cell owns the value; host errno is scratch).

### 5.4 `exit` / `pthread_exit` / faults from inside a block

- Guest `exit()`/`_exit()` from a block: process-lifetime, host `_exit`
  path as today. Correct, unchanged (libdispatch does not care).
- Guest `pthread_exit()` from a block: **intercept by the in-block flag**
  (today it forwards to host `pthread_exit`, which would kill a pool
  thread or the app's main thread). Phase 1: convert to "return from
  block now" via a `sigsetjmp` guard installed in the trampoline
  epilogue path — the block unwinds to trampoline exit, dispose/finalise
  run, libdispatch reclaims its worker. Documented deviation: natively,
  `pthread_exit` on main kills the app thread with no return-to-pump;
  until agents 09/10 fault/longjmp machinery lands there is no faithful
  option, and returning is the only one that keeps the host pump alive.
  Revisit with 09/10 (23 §8).
- Guest fault (bad capture deref): existing `run_interp` fault paths
  report the guest PC; §5.1 makes it process-fatal and labelled. No
  host-side recovery — guest runtime semantics have none either.

## 6. The main queue: pump ownership and the two modes

### 6.1 Pump state machine — the rule everything hangs on

`tl` models pump ownership explicitly (23 §3.1). The guest main thread is
the host main thread running `run_interp()`; define:

```
MAIN_NOT_PUMPING      interpreting ordinary code (or blocked in a non-pump host call)
MAIN_PUMPING_DISPATCH inside tl_dispatch_main() (§6.4)
MAIN_PUMPING_RUNLOOP  inside a host CFRunLoopRun-class call, or a tl-emulated loop (§6.3)
MAIN_IN_MAIN_BLOCK    a main block is executing on main; queue/runloop wait
```

Transitions into a pumping state happen **only at pump call sites**:
`dispatch_main()`, a host `CFRunLoopRun`/`NSApplicationMain` (mode B),
a guest-CF wait primitive hooked as a pump opportunity (phase 2), or the
`tl`-emulated headless loop (mode A tests/CLI). **Explicitly not pump
sites:** `sleep`/`read`/`poll` waits, `pthread_join`, semaphore/futex
waits, ordinary host calls generally. Pumping at host-call boundaries
inside `run_interp()` is a correctness bug, not an optimisation: blocks
enqueued during setup would run mid-`printf` before the guest reaches its
runloop, which no native program can observe and real programs depend on
not happening. While `MAIN_NOT_PUMPING`, overdue main work simply waits —
lateness is never incorrectness; earliness is. A diagnostic watchdog may
*log* a `dispatch_sync(main)` deadlock with guest PCs; it must never
"fix" it by pumping.

### 6.2 Mode A — tl-owned main queue (phase 1, headless)

Chosen when no host runloop/broker will pump (today's CLI/headless world):

- `dispatch_get_main_queue()` returns the address of a static `tl`
  sentinel struct (never dereferenced by guest; guest code only holds,
  compares, and passes it back — all queue-taking wrappers intercept).
- `dispatch_async(main, b[, _f])`: proxy → append to tl main list
  (mutex + condvar) → signal pump. Tail order is FIFO; a main block that
  asyncs another main block appends it, never runs it inline.
- `dispatch_after(main, when, b)`: proxy → insert into the tl timer wheel
  (§7.2) → signal pump so its wait recomputes. At deadline the pump moves
  it to the queue tail; if no pump is active it sits there already-expired
  until a pump starts — including a pump started late by `dispatch_main()`.
- `dispatch_sync(main, b)` from a background guest thread: enqueue proxy +
  heap sync record (`done` flag + mutex/condvar); caller host-blocks in the
  intercept until the pump runs the block and signals. If main never
  pumps, this waits forever — native-equivalent (23 §3.3); there is no
  timeout in the API to honour. From main itself (§6.5): loud abort.
- `dispatch_once` targeting main is unaffected (token + proxy, host-owned).
- Pump loop (`tl_main_pump_loop`, entered from `tl_dispatch_main` §6.4 and
  later the guest-CF hook): loop { lock; move expired timers to tail in
  `(deadline, seq)` order; if queue empty, `pthread_cond_timedwait` on a
  monotonic clock with timeout = next deadline − now (∞ if none); pop one
  entry; set `MAIN_IN_MAIN_BLOCK`; run via §5 nested entry (main is inside
  a host call — save/restore applies); clear state; } — recompute the
  timeout at **every loop top**: the classic bug is computing the wait
  before running blocks and sleeping past a deadline a just-run block armed
  (self-re-arming `dispatch_after` chains must need no special path).
- No drain at exit (§2); `dispatch_release(main)` is a no-op (§6.5).

### 6.3 Mode B — host main queue (broker era, target topology)

Chosen once a host `CFRunLoop`/`[NSApp run]` or host `dispatch_main()` will
be the pump (agents-app/17 broker, 19 §6):

- `dispatch_get_main_queue()` forwards to the host singleton.
- `dispatch_async/main` submissions become
  `host dispatch_async_f(host_main, proxy, tl_block_f_invoke)` — the
  enqueue signals the host main-queue port and wakes the host pump by
  itself; **no private libdispatch symbols are needed** (23 §1.3).
- `tl` never pumps main itself in this mode: no `tl_main_pump_loop`, no
  guest-CF drain hook. Main blocks arrive via §5 **nested entry** on the
  host main thread, deep inside the host pump call, with the outer guest
  frame's `Cpu` saved/restored (§5.1). This is load-bearing from day one
  of mode B and is why the trampoline's nested path must be exercised by
  phase-1 fixtures (G5) even though phase 1 ships mode A.
- `dispatch_after(main, …)` forwards `(when, proxy)` to host
  `dispatch_after_f` untouched — host timer + host pump handle §7's
  two-delay semantics natively.
- Host APIs dispatching to the main queue (future Foundation broker)
  work transparently; this is mode B's whole advantage and mode A's fatal
  flaw (a host call given the sentinel pointer as a queue crashes).

**Mode selection (GC5).** Decided at process init, before guest `main`
runs, locked for process lifetime: launch-mode fact (brokered GUI →
B; headless/CLI/no-host-pump → A), overridable for tests by
`TL_GCD_MAIN=tl|host`. Any attempt to flip after the first
`dispatch_get_main_queue()`/submission — e.g. mode A currently running
when AppKit first loads mid-process — is a loud fatal until the broker
decision is made at launch time instead. Mixed per-queue modes are
forbidden: the handle kind must be identical for the life of the process
or guest pointer comparisons/caching break observably. Retirement rule:
mode A is retired — never left shadow-running — the moment a host pump is
present; a shadow tl queue would strand host-enqueued main work forever.
Verify with a fixture asserting one handle identity across the launch
shape that selects each mode (G8).

### 6.4 `dispatch_main()` — intercepted, never returns

`host_call_dispatch()`'s contract ("call fn, store x0, pc = LR") cannot
service a never-returning call (23 §2); `tl_dispatch_main()` handles it
by name, in both modes:

- **Mode A:** assert main host thread + `MAIN_NOT_PUMPING` + not already
  pumping; set `MAIN_PUMPING_DISPATCH`; run `tl_main_pump_loop()` forever.
  Process termination comes from a block calling guest `exit`, a fault
  (§5.1), or signals — exactly as natively.
- **Mode B:** call host `dispatch_main()` directly (dlsym'd once, cached);
  proxies run on main inside it via nested §5 entry. Taken only when no
  host runloop will ever pump.
- **Misuse = loud diagnostic, exit 126 class:** called from a non-main
  thread, from inside a main block, twice, or while
  `MAIN_PUMPING_RUNLOOP` is active (two loop owners — 23 §1.3). Never
  forward-and-hope into undefined host state. A guest that calls
  `dispatch_main()` and *then* `NSApplicationMain` (second call
  unreachable natively) gets the diagnostic at the second pump site, not
  silent acceptance.

### 6.5 Guards the wrappers must enforce

Host libdispatch enforces some of these; `tl` must not rely on it where
the host never sees the call (mode A) — and must enforce uniformly anyway:

- `dispatch_sync`(+`_f`) **to main from the main guest thread** (including
  from inside a main block, via the in-block flag / `tl_current_exec`):
  loud abort with both guest PCs. Never inline-run (breaks FIFO/serial
  semantics for blocks queued ahead), never forward-and-hang.
- `dispatch_sync` to the **same serial queue the caller is executing on**
  (custom queues too): same treatment. Tracked by the `_Thread_local`
  current-queue tag §5.3 sets at trampoline entry. (Concurrent/global
  self-sync is legal and forwards.)
- `dispatch_main` misuse (§6.4); `dispatch_release`/`dispatch_retain` of
  the main sentinel: no-ops (guest retain/release of the singleton must
  not corrupt tl state). On host queues (both modes): forward.
- `dispatch_set_target_queue(queue, sentinel)` and vice versa: trace-log
  and no-op in mode A (QoS games onto the sentinel are silently
  meaningless there — 23 §8); forward in mode B.
- NULL queue/block/fn at any wrapper: loud fatal naming the API. Host
  behaviour is undefined; `tl` chooses diagnosable.
- Queue/QoS *pointer-to-struct* arguments (future attr objects):
  unsupported-till-audited, fail loud. Today's attr is bitmask constants
  and forwards bit-exact.

## 7. `dispatch_after` in tl

Decomposition (23 §5.1): deadline → *enqueue* → queue execution. Only the
first step is clock-driven; tests assert timing only in the presence of a
named pump.

| Target | At deadline | Then |
|---|---|---|
| Global/custom (host) | Host `dispatch_after_f(when, q, proxy, tramp)` fires, enqueues | Runs on next worker — **independent of main pumping** |
| Main, mode B | Host timer fires, enqueued to host main queue, port signalled | Next host pump iteration |
| Main, mode A | Tl wheel moves proxy to main tail, signals pump (§6.2) | Next tl pump iteration; expired-and-waiting if no pump active |

Mode-A wheel (GC5): one list sorted by `(deadline_ns, seq)`, guarded by
the pump mutex; insertion signals the pump condvar (an earlier deadline
must shorten the current wait); the pump moves every `deadline ≤ now`
entry to the tail **in list order** before draining — timer-enqueue
moment is the pump's processing time, and there is no priority between
expired timers and queue tail beyond that FIFO. Real host monotonic time
only (`clock_gettime(CLOCK_MONOTONIC)` / `mach_absolute_time` converted);
no virtual clock (`TL_MAX_STEPS` slowdown makes timers read "already
expired" at a late pump — native slow-machine behaviour).

Deadline decoding (`when`, `uint64_t` ns, 23 §5.3): high bit set →
walltime epoch (convert via `CLOCK_REALTIME` at pump time; accept
clock-step early/late as host does); `DISPATCH_TIME_FOREVER (~0ULL)` →
never fires (drop with trace — observably identical); otherwise
uptime-epoch ns, where `dispatch_time(DISPATCH_TIME_NOW, delta)` was
already computed by the *forwarded host* `dispatch_time` (§8 scalar tier),
so no epoch conversion is needed. Past/overflowed deadlines fire at the
next pump opportunity. Worker-queue `dispatch_after` forwards `when`
untouched — host decodes flavour, coalescing and sleep/wake.

Adjacent APIs (`dispatch_source` timers, `dispatch_block_create/cancel`)
are phase 3 (§8): same proxy/trampoline/wheel once those exist; until
then fail loudly rather than forwarding a guest handler block.

## 8. API tiers and phasing

Per-symbol decisions in `resolve_symbol()`/`host_call_dispatch()` (§3).
**Forward** = generic host path correct as-is. **Wrap** = intercept +
proxy (§4–5), then host call. **Emulate** = tl implements (§6–7).

| Symbol(s) | Tier | Notes |
|---|---|---|
| `dispatch_get_main_queue` | Emulate (A) / Forward (B) | §6.3; locked per-process |
| `dispatch_get_global_queue`, `dispatch_queue_create`, `dispatch_queue_get_label/qos_class`, `dispatch_semaphore_*`, `dispatch_set_target_queue` (host queues) | Forward | Opaque host handles round-trip via guest memory; label strings are host pointers at guest VAs |
| `dispatch_get_current_queue` | Forward outside blocks; synthetic inside (§5.3) | Intercepted wrapper |
| `dispatch_retain/release` | Forward (host queues) / no-op guard (sentinel) | §6.5 |
| `dispatch_time`, `dispatch_walltime` | Forward | Pure scalar; `tl` consumes the result (§7) |
| `dispatch_async/sync` (+`_f`), `dispatch_after` (+`_f`) | Wrap (+ Emulate-for-main in mode A) | Proxy §4, trampoline §5, guards §6.5 |
| `dispatch_once` (+`_f`) | Wrap | Token pointer forwards as-is (host atomics on guest VA); once-claim §4.4 |
| `dispatch_main` | Emulate (A) / Forward-forever (B) | §6.4; never returns either way |
| `dispatch_group_create/async/notify/wait`, `dispatch_apply`, `dispatch_barrier_async/sync` (+`_f`) | Wrap (phase 2) | All reuse proxies; group `wait` from main must **not** pump (§6.1) — it blocks like `pthread_join` |
| `dispatch_source_create/set_*`, `dispatch_block_create/cancel` | Wrap (phase 3) | Handler blocks via same trampoline; loud-fail until then |
| `_Block_copy/release/object_assign/dispose` | Wrap for guest blocks | §4.2; host proxies never reach guest code |
| `_NSConcreteStack/Global/MallocBlock` (data symbols) | Forward (binding only) | Loader binds host addresses today; 22 §4.1 cell binding is a phase-2 prerequisite for embedded-runtime classification confidence |

**Phase 0 (safety, immediate — GC1):** tier table + deny/wrap sealing in
`resolve_symbol()`; block-taking symbols fail loudly (exit 126 class);
scalar forwards unblocked from day one. No GCD feature is usable yet and
none can crash the host.

**Phase 1 (headless GCD — GC2–GC5):** minimal `_Block_copy/release`
emulation for no-copy-helper blocks (loud otherwise); proxy snapshot for
global + by-value-only stack/heap blocks (loud on `HAS_COPY_DISPOSE`);
trampoline with fresh/nested entry + stack pool; host global/custom
queues; `tl` main queue (mode A) + `dispatch_main` pump + `dispatch_after`
wheel; guards (§6.5); `once`, semaphores as fixture plumbing. Exit
criterion: gates G1–G6 (§10).

**Phase 2 (GC6–GC7):** copy/dispose-helper emulation (22 §5 — guest heap
materialisation replaces the snapshot; `block_for_x0` becomes the heap
block); groups/apply/barriers; guest-`CFRunLoop` wait-primitive pump hook
(23 §3.2 row 3: wait = min(runloop timeout, next main deadline), service
main queue, return). Exit criterion: G7 + a guest-CF-driven fixture.

**Phase 3 (GC8–GC9):** `dispatch_source` timers/handlers; mode B gated on
the agent-17/19 broker (incl. launch-time mode selection); ObjC
autorelease-pool-per-block for v2 guest ObjC (pool model owned by agent
17; trampoline drains a *guest* pool around blocks in that world).

## 9. Work list for the integrator (GC1–GC9)

Prerequisites owned by sibling docs (verify at gate time, do not
re-design here): guest-TLS/`errno` model and `tl_self_ctx`-style
per-thread identity (`agents-node/11`, `12` lineage — §5.3 notes where it
plugs in); fault/longjmp machinery for faithful `pthread_exit` semantics
(agents 09/10 — §5.4 stopgap until then); broker + `[NSApp run]` pump for
mode B (agents-app/17, 19).

| ID | Change | Gate |
|---|---|---|
| GC1 | Tier table + sealing in `resolve_symbol()`; `dispatch_*`/`_Block_*` name intercepts stubbed in `host_call_dispatch()`; phase-0 deny list (loud stub for every Wrap/Emulate symbol; `_Block_object_assign/dispose` denied until GC6). Verify trace shows no raw host address for a Wrap-tier symbol. | G1 (trace part) |
| GC2 | `TlBlock` proxy + snapshot (§4.2 steps 1–4,6; loud `HAS_COPY_DISPOSE`), `_f` proxy (§4.3), minimal guest `_Block_copy/release` (no-copy-helper subset), probing-read validation. `_f`-fn and block paths share one record/trampoline. | G1, G2 |
| GC3 | `tl_enter_guest_block` trampoline: fresh/nested classification, wholesale `Cpu` save/restore, guest-stack pool (§5.2; incl. region-removal/arena prerequisite check), depth cap, rc-labelled fatal (§5.1), in-block `pthread_exit`→return (§5.4), current-queue tag + `errno` sync (§5.3). Host-worker-stack measurement fixture. | G1–G6 |
| GC4 | Host-queue submission wrappers: `async/sync/after/once` (+`_f`) → `dispatch_*_f(host_q, proxy, tl_block_f_invoke)`; once-claim protocol (§4.4); self-sync-to-main/serial guards call-sites (§6.5, completes in GC5 for mode A). | G1, G4–G6 |
| GC5 | Mode A: sentinel handle, main list + condvar, timer wheel (§7), `tl_main_pump_loop`, `tl_dispatch_main` (mode A arm), mode-A `sync(main)` completion records, mode selection plumbing (`TL_GCD_MAIN`, locked-at-init flag) with mode-B arms stubbed to loud-fail until GC8. Pump state machine transitions (§6.1) asserted in trace. | G2, G3, G5, G6 |
| GC6 | Copy/dispose emulation per 22 §5 (guest heap materialisation, `_Block_object_assign/dispose` BYREF/BLOCK/OBJECT kinds, dispose pairing invariant). Replaces snapshot step 4; `block_for_x0` = guest heap block. Nested-block + `__block`-mutation fixtures mandatory before declaring done (23 §8). | G7 |
| GC7 | Phase-2 APIs: groups, `dispatch_apply`, barriers (all `_f`-transported); guest-CF pump hook (wait primitive). Group-wait-from-main blocks without pumping. | G7, G8 (guest-CF part) |
| GC8 | Mode B: host-main forwarding arms in every wrapper (§6.3), host `dispatch_main` arm (§6.4), launch-time selection with broker (17/19), mode-A retirement path. Gated on broker landing; fixture pumps main queue both ways, asserts single handle identity. | G8 |
| GC9 | Phase 3: `dispatch_source` timers/handlers, `dispatch_block_create/cancel`; ObjC pool-per-block hook (with agent 17). Loud-fail until landed (GC1 list shrinks, never silently forwards). | — (stretch) |

**Files.** New `src/gcd.c` + `src/gcd.h` (proxies, trampoline, main queue,
wheel, pump) beside the pthread shims; `src/tl.c` gains only the
`host_call_dispatch()`/`resolve_symbol()` entries and exposes the minimal
internals GCD needs (`Cpu` save/restore entry, `strip_pac`, region probe
reads, `run_interp`); Makefile adds `src/gcd.c` to the `tl` link line
(one line — the build is currently `src/tl.c src/host_call.s`). If
extracting those internals balloons, fold GCD into `tl.c` phase-1-style
next to the pthread shims rather than widening the internal surface
speculatively — the split is organisational, not semantic. No host
private libdispatch symbols at any phase (§6.3).

**Deliberately not in the work list:** tl-owned queues for global/custom
(only main is ever tl-owned, and only in mode A); fake-host-block mirrors
for GCD (22 §6 is for block-only APIs); pumping anywhere except §6.1 pump
sites; inline-running a self-synced main block; a virtual clock;
per-block `mmap` stacks.

## 10. Gates G1–G8

Native-behaviour spot-checks on the x86_64 host first (23 §7): main
self-sync diagnosis, `dispatch_after(main)` with/without pump,
`dispatch_main` + timer chain, coalescing tolerance under load. Then
arm64 fixtures (`tests-src/` pattern, `clang -target arm64-apple-macosx13.0
-fblocks`), every run under a **wall-clock timeout** harness —
`TL_MAX_STEPS` cannot bound a pump loop (host code, not guest
instructions) — and `TL_TRACE_IMPORTS=1` asserting each `dispatch_*` hits
its tier (a raw host address for a Wrap-tier symbol is a phase-0
regression, full stop).

| Gate | Fixture | Expected | Phase |
|---|---|---|---|
| G1 | Global async: `dispatch_async(global, ^{ atomic-inc })` ×N semaphore-joined on guest main; exact total printed; ×3 identical | Exit 0, exact N, tier-correct trace | 1 |
| G2 | Main without pump: `dispatch_async(main,{flag=1})`, print flag, return | Flag 0, exit 0, block never ran. Pins §6.1 against over-eager pumping | 1 |
| G3 | `dispatch_main`: enqueue main block + `dispatch_after(main,50ms)` block that checks order and `exit(7)`; call `dispatch_main()` | Exit 7, elapsed ≥50 ms, async block before timer block. Success path never returns — exit comes from the block | 1 |
| G4 | `dispatch_after` floors: global-queue afters at 0/+30 ms record `mach_absolute_time` deltas; `DISPATCH_TIME_FOREVER` sentinel | ≥ deadline (generous upper bound), zero/negative fires promptly, FOREVER never fires | 1 |
| G5 | `dispatch_sync(main)` from background while main pumps (G3 variant); plus nested `dispatch_sync` to a different serial queue from inside a block (depth-2, §5.1 restore proof via post-call checksum local) | Sync completes, flag visible, outer registers intact | 1 |
| G6 | Self-sync guard: `dispatch_sync(main,…)` on main; also sync-to-current-serial-queue from its own block | Loud diagnostic + nonzero exit within timeout — never a hang, never inline-run | 1 |
| G7 | Stack-block capture with `__block` counter + nested block + gone frame (22 F6/F7 shape): function returns, stack scribbled, `dispatch_after(global)` fires, group-notify prints final value | Exact final value; dispose counter == 1. Phase 1 must fail this loudly (that failure is G7's phase-1 expectation); green from GC6 | 2 |
| G8 | Mode/launch shapes: (a) guest-CF pump fixture — main blocks/timers run only across loop iterations, finite-timeout run returns at min(timeout, next main deadline); (b) mode-B candidate shape once broker exists — main blocks arrive via host pump, handle identity stable for process life | As stated per shape; no mid-process mode flip ever observable | 2/3 |

Stretch (not gating): `dispatch_apply` 1000-iteration exact-total under a
guest mutex (22 F4 shape); recursive-block host-stack probe (§5.2);
`dispatch_once` ×100 loop with dispose-count == 100 for never-invoked
wraps (22 F5 shape, phase 2).

## 11. Rejected designs

| Design | Why rejected |
|---|---|
| Forward guest blocks to host libdispatch (status quo) | Host `_Block_copy`/invoke executes arm64 as x86_64 (23 §2). The crash this spec exists to prevent. |
| `tl`-owned queues for *all* queues (reimplement libdispatch) | QoS, barriers, workqueue management, timer coalescing are host libdispatch's job and already correct in-process. tl ownership is needed only where *pump timing* is guest-visible: main, mode A. |
| Fake host-block mirror as GCD transport (22 §6 for queue APIs) | Unnecessary where `_f` twins exist: forged refcount encoding + host copy/dispose stubs buy risk for zero capability. Mirror stays reserved for block-only APIs (22 §9.4). |
| Pump main queue at host-call boundaries / in `sleep`/`join` waits | Breaks setup-ordering semantics real programs depend on (§6.1); creates re-entrancy through every indirect guest call. Deadlock diagnostics yes, stealth pumping no. |
| Inline-run `dispatch_sync(main)` from main | Violates serial FIFO for blocks already queued ahead; native diagnoses and aborts (§6.5). |
| Both modes live / flip mode when AppKit loads | Two divergent main queues strand work (host-enqueued blocks invisible to a tl pump and vice versa). One mode, chosen at launch, locked (§6.3). |
| Virtualised clock for timers | `TL_MAX_STEPS` already decouples guest progress from wall time; timers on real monotonic time match native slow-machine behaviour and keep `dispatch_after` floors honest (§7). |

## 12. Risks and open questions (inherited from 23 §8, owned here)

- **Copy-helper emulation (GC6) is the long pole.** `__block` reboxing +
  object retains inside guest helpers that call back into `tl`
  (`_Block_object_assign`) are easy to get subtly wrong: double-retain
  leaks benign, use-after-dispose not. Needs nested-block and
  two-queue `__block`-mutation fixtures before "done".
- **Mode selection must happen exactly once, before guest `main`.** If
  the broker decision lands later, pre-broker processes are mode A
  forever — fine — but the code path must not allow a mid-process flip
  when AppKit first loads. Gate on a build/launch-time fact (G8).
- **Host dispatch worker stack size** vs interpreted recursion (§5.2):
  measure; alternate host stack or documented depth limit.
- **`pthread_exit` from blocks** (§5.4) is a stopgap until agents 09/10;
  main-queue semantics are the known deviation.
- **QoS on the sentinel** (mode A): `dispatch_set_target_queue` games are
  trace-logged no-ops (§6.5); correct for the singleton, surprising only
  to code that expects QoS plumbing onto main.
- **Open corpus questions** (cheap `tl-list-imports` greps, price phases):
  does any target GUI guest call both `dispatch_main()` and
  `NSApplicationMain`? Are `dispatch_source` timers used by the GUI
  corpus (GC9 urgency)? Is `_f`-form GCD used at all (GC4's guest-fn path
  could be deprioritised if the corpus is block-only)?

## 13. References

- `agents-app/23-gcd.md` — primary input: §1 host contract, §2 hazard,
  §3 pump state machine/sites, §4.2 proxy, §4.3 trampoline, §4.4
  `dispatch_main`, §4.5 mode fork, §4.6 guards, §5 timers, §6 tiers,
  §7 verification, §8 risks.
- `agents-app/22-blocks.md` — §4 loader/intercept prerequisites, §5 guest
  `_Block_copy` emulation + dispose pairing, §6 host mirrors (reserved
  for block-only APIs), §7.2 per-thread contexts, §9.1–9.2 GCD catalog +
  `_f` preference, §11 lock/identity rules, F1–F11 fixtures.
- `agents-app/19-eventloop.md` §6 — host-pump topology mode B plugs into;
  `agents-app/17` broker lineage for GC8.
- SDK headers (`dispatch/queue.h`, `once.h`, `group.h`): `_f` twin
  inventory and the `_f`-context-not-retained ownership rule (§4.4).
- `src/tl.c`: `resolve_symbol()`, `host_call_dispatch()`,
  `run_guest_fn2()`, `guest_thread_entry()`, `_Thread_local Cpu cpu`,
  `run_interp()` — current state per §1.

**One-line summary:** *host libdispatch runs the workers and the clocks
behind `_f`-transported proxies; `tl` owns guest block storage, the
trampoline entry discipline, and — in mode A only — the main queue and
exactly when it pumps, which is what makes `dispatch_async(main)`,
`dispatch_main`, and `dispatch_after(main)` mean the same thing under
translation as they do natively.*
