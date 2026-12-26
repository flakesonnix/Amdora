# 42 — JS `worker_threads` under tl: a second isolate on the existing guest-thread substrate

| | |
|---|---|
| Agent | 42/50 — `worker_threads` spec |
| Owns | What `new Worker()` needs from `tl` beyond what already works: the isolate-per-thread + libuv MessagePort model in guest terms, the hardening list for the existing `pthread_create` substrate, and the W-gate ladder. **No new subsystem: no fork, no second loader, no `tl`-side Worker/MessagePort implementation.** |
| Inputs | `agents-node/17-npm-cli.md` §4/§7 (Worker is explicitly *not* on the `npm --version` path; its M4 eval probe becomes gate W1 here), `agents-node/06-v8-startup.md` (process-wide V8 sandbox/platform, per-isolate snapshot deserialize), `agents-node/03-libuv-init.md` (fd/pointer identity, `uv_async` wake via `EVFILT_USER`/pipe), `agents-node/09-atomics.md`, `agents-node/11-tls.md`, `agents-node/12-pthread-keys.md`, `agents-node/20-integration-plan.md` (M4/M6 gates, risks R3/R5/R6/R7), `src/tl.c` (`host_call_dispatch` `pthread_create/join/detach/self/equal/exit`, `guest_thread_entry`) |
| Output | This design. No code in this document's diff. Gates in §7 are the acceptance criteria. |

**Decision in one paragraph:** a JS Worker is *guest code creating a second
V8 isolate on a new guest thread inside the same process* — and `tl`
already creates real host threads per guest thread (`pthread_create`
intercept → `guest_thread_entry` → `run_interp()` on a per-thread guest
stack, `_Thread_local Cpu`). So `tl` adds **no Worker machinery at all**:
Node's own C++ (`internalBinding('worker')`, `src/node_worker.cc`) runs
interpreted, calls `uv_thread_create_ex` → `pthread_create` (intercepted
today), builds a second isolate + its own `uv_loop_t` + environment on
that thread, and communicates through entangled `MessagePort`s whose
entire implementation is a mutex-protected queue in shared guest heap
plus a `uv_async_t` wakeup on the receiving loop (`src/node_messaging.cc`)
— again all guest code over host trampolines `tl` already forwards.
What remains is hardening of that substrate, each item driven by a
concrete Worker-only failure mode (§5), plus a gate ladder (§7) that
starts exactly where `agents-node/17` §4/§7 parked it: post-M3/M6,
never gating `npm --version` on it.

---

## 1. The one-paragraph model (what is true, what is not)

| Claim | Verdict |
|---|---|
| One Worker = one new host thread, one new guest thread, one new V8 isolate, one new `uv_loop_t`, one new Node `Environment` — in the **same process and address space** | ✅ True. Isolates share the process-wide sandbox reservation, code range, and `MultiIsolatePlatform` created once by the main isolate (`agents-node/06` Phases 2/4/7); the snapshot blob/`SnapshotData` is shared, the *deserialized heap* is per-isolate. |
| `tl` must fork/re-exec/`tl-run` per Worker | ❌ False and wrong (§6). That would destroy the shared-heap queue, `SharedArrayBuffer` backing stores, and fd/pid identity everything below relies on, at 10⁸-instruction-per-isolate cost. |
| MessagePort is an OS pipe/socketpair with marshal-in-`tl` | ❌ False. A port is a guest `uv_async_t` handle on its owner's loop + a `std::queue` of serialized `Message`s guarded by a guest `Mutex`. `postMessage` structured-clones into heap buffers via guest V8; the only kernel object involved is libuv's async wakeup (`EVFILT_USER` kqueue or the fallback pipe) on the destination loop. |
| The worker's thread entry is a `tl` concept | ❌ False. It is a guest function pointer (`Worker::Run` lambda) handed to `pthread_create` as `x2`; `tl` just interprets from it with `x0 = Worker*` (identity pointer, same process). |
| Worker failure isolation includes `tl` faults | ❌ False in v1 (§5.3): a JS exception becomes `error`+exit 1 in the parent, but a `tl` fault (undef 126 / bad address 139 / step budget 124) on the worker thread stays process-fatal, loudly labelled. Never silently converted to a JS error. |

## 2. What `new Worker()` actually builds (guest-side, verified against Node v22 source)

File references are `nodejs/node` v22.14.0 `src/` unless noted; the
pinned bottle may be a newer major (`agents-node/17` §1) — the invariants
below (own loop, own isolate, `uv_thread_create_ex`, `uv_async` ports)
are stable across majors, exact lines are not (§8).

1. **JS constructor** (`lib/internal/worker.js`): validates options,
   serializes `workerData` (structured clone, or JSON under
   `serializer: 'json'`), filters `execArgv`, snapshots `env`
   (or `SHARE_ENV`), creates the parent `MessagePort` half of an
   entangled pair, then `internalBinding('worker')` C++ constructor
   (`Worker::New`, `node_worker.cc`): stores the child's
   `MessagePortData` as `child_port_data_`, resource limits, and the
   worker URL/`eval` string. No thread yet.
2. **Thread creation** (`Worker::StartThread`, called from JS
   `.startThread()`): computes `stack_size_` from
   `resourceLimits.stackSizeMb` (field default 4 MiB, `node_worker.h`;
   floored at Node's `kStackBufferSize`), then
   `uv_thread_create_ex(tid, {UV_THREAD_HAS_STACK_SIZE, stack_size}, lambda, w)`.
   Guest libuv POSIX path: `pthread_attr_init` +
   `pthread_attr_setstacksize` (guest-memory attr) + `pthread_create`.
   **Under `tl` this lands in the `pthread_create` intercept** — the
   guest attr is ignored today (§5.1).
3. **Thread entry (guest lambda):** captures the native stack top from
   `&arg` — i.e. the *guest* `SP` under `tl`, near the top of `tl`'s
   guest stack — and computes `stack_base_ = stack_top − (stack_size −
   kStackBufferSize)`. This is a load-bearing address: it becomes the
   V8 stack limit for the new isolate
   (`constraints.set_stack_limit(stack_base_)` in
   `UpdateResourceConstraints`, re-asserted via
   `isolate->SetStackLimit(stack_base_)` after the first `Locker`).
   §5.1 is entirely about keeping this arithmetic honest.
4. **`Worker::Run()`** (all guest code, on the new guest thread):
   - `WorkerThreadData`: `uv_loop_init` **own loop**; `NewIsolate(params,
     &loop_, platform_, snapshot_data_)` — second isolate, same
     platform/sandbox/snapshot, `resourceLimits` applied to
     constraints (old/young/code-range/stack limit).
   - Context from the shared Node snapshot (or built from scratch),
     `CreateEnvironment(..., isMainThread=false, threadId=n)`: fresh
     `process` object with `isMainThread=false`, `threadId`,
     deserialized `workerData`, `parentPort` (next step).
   - `CreateEnvMessagePort`: moves the pre-entangled
     `child_port_data_` into a `MessagePort` on the worker loop. It is
     usable by user code from the first bootstrap line; messages the
     parent sent before the thread even started are already sitting in
     that queue (§3).
   - `LoadEnvironment` → worker bootstrap (`internal/main/worker_thread`):
     loads the file/`eval` script, wires `console.log` to the inherited
     stdout/stderr fds, installs the worker's uncaught-exception
     plumbing. User code runs here.
   - `SpinEventLoopInternal(env)` — the **worker's own loop** runs
     until drained/stopped. The parent's loop is untouched except via
     ports, `uv_async`, and the shared libuv threadpool (§4).
5. **Teardown, in order** (`~WorkerThreadData` + lambda epilogue):
   unregister + `Dispose()` the isolate running the worker loop until
   the platform finishes, `CheckedUvLoopClose`, then schedule
   `SetImmediateThreadsafe` on the **parent** env; that callback (on
   the parent loop thread) calls `uv_thread_join` and emits the
   parent-side `exit` event with the exit code. So the parent joins
   from inside its own loop callback — a short, native-shaped
   `pthread_join` inside `tl`'s dispatch on that thread (§4).

Exit-code contract (guest-enforced, no `tl` role): clean drain → 0;
uncaught exception / `process.exitCode` misuse → 1 with an `error` event
on the parent; `worker.terminate()` → parent-side `Worker::Exit` →
`Stop(env)` → V8 `TerminateExecution` + loop wake → exit 1. Worker JS
`process.exit(n)` stops only that worker with code *n* (env exit
handler), which is exactly why §5.3 must verify no worker path reaches
`tl`'s libc `exit` intercept.

## 3. MessagePorts via libuv — queue + `uv_async`, no `tl` marshal

Verified shape (`src/node_messaging.cc`):

- `MessageChannel`: two `MessagePort`s on the *same* loop entangled in a
  `SiblingGroup` (`MessagePortData::Entangle`). A `Worker`'s
  parent/child pair is the same object graph, pre-entangled across
  loops before the thread starts.
- `port.postMessage(value[, transferList])`:
  1. Guest `v8::ValueSerializer` structured-clones the value into a
     `malloc`'d byte buffer; transfer-list `ArrayBuffer` backing
     stores, `SharedArrayBuffer` backing stores, compiled Wasm modules,
     and transferable host objects (other ports, `FileHandle`s, …) are
     collected onto the `Message` as `shared_ptr`s — pointers, not
     copies, because sender and receiver share this address space.
     Transferred `ArrayBuffer`s are detached in the sender *after*
     successful serialize.
  2. `SiblingGroup::Dispatch` → destination `MessagePortData::
     AddToIncomingQueue(message)` under the port's guest `Mutex`
     (`incoming_messages_.emplace_back`), then
     `owner_->TriggerAsync()` → `uv_async_send(&async_)` on the
     **destination loop**. Note: the queue lives in heap shared by both
     threads, so a message posted to a not-yet-running (or briefly
     stopped) port cannot be lost — the mutex + queue make wakeup
     coalescing (`uv_async_send` is explicitly coalescing) safe.
  3. Destination loop wakes: guest libuv `uv_async` on Darwin is
     `EVFILT_USER` on the loop's kqueue when available, else a
     `pipe(2)` fallback (`agents-node/03` §3.1) — both are host fds,
     identity-forwarded by `tl` for free. `OnMessage` drains the queue
     under lock, `Message::Deserialize` runs guest `ValueDeserializer`
     in the destination isolate (delegate mints the receiving ports,
     attaches SABs to that isolate, `TransferArrayBuffer`s the moved
     backing stores), then JS `emitMessage` fires `'message'` /
     `onmessage`. `start()`/`stop()` gate only the JS-visible delivery
     (`receiving_messages_`), not queueing; `ref()`/`unref()` is
     `uv_handle` refcounting against that loop's liveness — all guest.
- **Close:** `port.close()`/disentangle enqueues a close sentinel
  (`Message` with null buffer); a detached port's `postMessage` still
  serializes (for spec-visible transfer-detach side effects) and drops.
- **`BroadcastChannel`** is the same mechanism with a *named*
  `SiblingGroup` and >2 ports; transferables are rejected with multiple
  destinations. It comes free with the port path and needs no separate
  gate beyond a stretch probe (§7).
- Serialization format is V8's; `serializer:'json'` is a JS-layer
  `JSON.stringify/parse` choice. Either way **all bytes are produced
  and consumed by guest code in guest heap**. A `tl` intercept of
  `postMessage`/`uv_async_send`/queue internals would be reimplementing
  guest logic host-side and would break transfer/detach/SAB attachment
  semantics. Explicitly rejected (§6).

`tl` surface actually exercised, all pre-existing: guest `pthread_mutex_*`
on guest-memory mutexes (host trampolined, identity objects —
`agents-node/03` §7), guest `malloc/free`, `kqueue/kevent` or
`pipe/read/write` wakeup, and — for step 2 — the **cross-thread
guest-mutex + guest-atomics** correction of `agents-node/09`: the queue
mutex's fast path is guest spinlock atomics (`SWPAL/STLR` class), which
must be real hardware atomics on guest words, not an interpreter lock,
because the two guest threads genuinely run in parallel on two host
threads.

## 4. Why `pthread_create` already covers creation — and its exact edges

Current substrate (`src/tl.c`, `host_call_dispatch` + `guest_thread_entry`;
line numbers drift as parallel agents edit this file — cite by name):

- `pthread_create(&tid, attr, start, arg)`: `attr` ignored (trace line
  only); `ThreadCtx{guest_start=x2, arg=x3}` linked under
  `g_threads_lock`; host `pthread_create(guest_thread_entry)`; host
  `pthread_t` written to `*tid` in guest memory. Guest treats it as
  opaque (libuv does).
- `guest_thread_entry(ctx)`: `mmap` 8 MiB guest stack + guard page,
  fresh `Cpu` (`_Thread_local`), `sp` = stack top &~15, `pc=guest_start`,
  `x0=arg`, `x30=0` (the `pc==0` return sentinel), `run_interp()`,
  capture `retval`, drain TLV dtors, free-if-detached, `munmap` stack,
  return `retval` as the host-thread value for `pthread_join`.
- `pthread_join(tid, &ret)`: host join on the calling guest thread
  (blocks that host thread inside dispatch — no `tl` lock held across
  it), writes back retval, removes+frees `ThreadCtx`. Worker joins are
  joinable (never detached), so the free-at-join path is the live one.
- Two stacks exist and must not be conflated: the **host stack** runs
  `tl`'s interpreter loop and any nested host call (its depth is a
  `tl` implementation concern, default-sized today), the **guest stack**
  is the `mmap`'d region guest `SP` walks. `stack_base_` (§2 step 3) is
  computed from the guest stack; V8's overflow checks read guest `SP`.
  All stack-size reasoning in §5.1 is about the guest stack only.

Shared-process resources the second isolate reuses, no `tl` action:
libuv **threadpool** (`UV_THREADPOOL_SIZE`, default 4 — worker-loop
`uv_queue_work` completions post to the worker loop's `wq_async`, parent
completions to the parent's; one pool, per-loop wakeup handles), V8
platform worker threads (`agents-node/06` Phase 2 — these are *not*
Workers; they enter isolates transiently for GC/compile tasks and are
the other reason TLS must be per-guest-thread uniform, §5.2), fds 0–2
(console of the worker is the parent's tty/pipe), cwd/env (env is
snapshotted per `Worker` options in guest JS, not inherited live).

## 5. The hard edges (each = mechanism → failure signature → required fix)

### 5.1 `pthread_attr` ignored ⇒ `stack_base_` can leave the guest stack

- **Mechanism:** `Worker::StartThread` requests `stackSizeMb`
  (default 4 MiB; users set e.g. 16 MiB for deep-recursion workers)
  via `uv_thread_create_ex` → guest `pthread_attr_setstacksize` →
  `pthread_create`. `tl` ignores `attr` and gives every guest thread an
  8 MiB guest stack. The guest entry lambda then derives
  `stack_base_ = guest_top − (requested − kStackBufferSize)`.
- **Failure modes:** requested ≤ 8 MiB → harmless slack (V8's limit is
  stricter than the real stack; `resourceLimits.stackSizeMb` is then a
  lie in the permissive direction — acceptable, note it). Requested
  > 8 MiB → `stack_base_` sits *below* the allocation: V8 believes the
  stack extends past the guard page into whatever `tl` mapped next;
  deep recursion silently reads/writes the wrong region (the
  interpreter's `rd_mem` may even succeed there) instead of producing
  a catchable `RangeError`. The current one-page guard only fires if
  `SP` crosses the exact bottom page.
- **Required fix (WK1):** record the requested stack size in `tl`, then
  size the guest stack from it. Do **not** parse Darwin's opaque
  `pthread_attr_t` layout: intercept the guest calls that build it —
  `pthread_attr_setstacksize(attr, size)` (and
  `pthread_attr_setstack`) — into a small side table keyed by guest
  attr VA, consumed and cleared by the following `pthread_create`
  intercept. Unknown/`NULL` attr → today's 8 MiB. Clamp:
  `guest_stack = clamp(requested, 1 MiB, 64 MiB)` rounded up to host
  page (guest arches here are 16 KiB; rounding up is safe), keep the
  bottom guard page, store it in `ThreadCtx` instead of the hardcoded
  `8*1024*1024`. The **host** pthread keeps its default stack — mapping
  the requested size onto the host attr would conflate the two stacks
  (§4) and can starve the interpreter loop for small requests. This
  same table serves V8 platform threads and any libuv
  `uv_thread_create_ex` caller (`agents-node/17` §4 gap 1, G3).
- **Interaction to preserve:** whatever runs guest threads in future
  (block cache/JIT) must keep guest `SP` on this `tl`-allocated guest
  stack with the requested extent — `stack_base_` arithmetic is guest
  code reading guest `SP`; running guest code on a host stack breaks
  it silently. Flagged for the JIT spec (`agents-next/33` lineage).

### 5.2 TLS / pthread keys / `errno`: first place churn makes leaks fatal

- **Mechanism:** V8's `g_current_isolate_` and per-isolate thread data
  are guest `thread_local`s (`__tlv_bootstrap` path,
  `agents-node/11`); V8/libuv/absl also use `pthread_key_*` with guest
  destructors (`agents-node/12`); errno via guest `__error` cell
  (`agents-node/11` §5.5). A Worker thread is the first guest thread
  whose TLS must be *fully independent* of the main thread's (its own
  isolate pointer) **and** whose teardown runs repeatedly in one
  process — a single `npm --version` never exercises either.
- **Failure signatures if skipped:** host-`_tlv_bootstrap` passthrough
  returns host-keyed garbage (reproduced crash class,
  `agents-node/11` §3.1); host-registered guest key destructors execute
  arm64 bytes as x86_64 at worker-thread exit (`agents-node/12` §1.1) —
  i.e. "works until the first worker exits"; per-worker TLS blocks
  leaked (never drained) grow without bound across W5 churn.
- **Required (prerequisite, owned by 11/12 — verify current state at
  gate time, do not re-design here):** descriptor-emulated guest TLS
  with per-guest-thread blocks, `tl`-virtualized `pthread_key_*` with
  guest destructors drained via the interpreter, per-thread guest
  `errno` synced only at host-call boundaries. The drain points
  already exist in shape: `guest_thread_entry` epilogue (before the
  guest-stack `munmap` — destructors legitimately touch TLS and stack)
  and the main-thread exit path. W0 (§7) is 11/12's acceptance test
  re-run through *worker-shaped* churn.
- **Known race to fix with it (WK2):** `ctx->host` is stored after the
  host `pthread_create` returns, so a fast-exiting worker thread can
  run its epilogue (`detached` check under `g_threads_lock`) before its
  own `ThreadCtx` is fully published. Harmless for the joinable Worker
  path today (creator is blocked in dispatch until the store+`*tid`
  write complete), but TLS/errno lookup by scanning `g_threads` would
  race — hence 12's `_Thread_local ThreadCtx *tl_self_ctx`, set first
  thing in `guest_thread_entry` (and at main setup), which WK2 adopts
  as the O(1) home for TLS state, `errno` cell, step/thread identity,
  and the §5.3 main-vs-secondary distinction.

### 5.3 Exit/error/terminate must stay in-process — and `tl` faults must not

Three different "the worker stops" paths, three different owners:

| Path | Mechanism (all guest) | `tl` requirement |
|---|---|---|
| JS exception in worker | Node env catches, reports `error` on parent, exit code 1, parent loop unaffected | None, **except** prerequisite: guest C++ exception unwinding through interpreted frames (`agents-node/06` G4 / `agents-node/20` R2) must already work for the main isolate; the worker adds no new EH surface |
| `worker.terminate()` | Parent thread: `Exit()` → `Stop(env)` → V8 `TerminateExecution` + wake the worker loop; worker's next termination check (between bytecodes / at host-call boundaries in guest V8) unwinds JS, loop drains, exit 1 | None directly. Documented limitation: a worker blocked inside a long host call (`pthread_join` of a sub-worker, blocking `read`) notices termination only when that call returns — same class as native uninterruptible blocks. Throughput note: checks happen in interpreted guest V8 at interpreter speed; allow generous W3 timeout |
| `process.exit(n)` in worker JS | Env exit handler → `Worker::Exit(n)`; worker only | **Verify, then fix if reached (WK3):** prove by fixture (W3) that this never reaches `tl`'s libc `exit`/`_exit` intercept (which calls host `_exit`, `src/tl.c` `host_call_dispatch`). If a path does reach it (native addon calling `::exit` from a worker thread), route by `tl_self_ctx`: main thread → current behaviour; secondary guest thread → unwind to the `pc==0` epilogue with the code as thread retval, never host `_exit`. `abort()` from any thread stays host `abort` (native semantics; process dies either way) |

And the negative rule: `run_interp()` return codes on a secondary
thread (124 step budget, 126 undef, 139-class fault exit) are
`tl`-internal failures, not JS errors. Today `guest_thread_entry`
discards the code (`(void)run_interp()`). **WK4:** store it in
`ThreadCtx`, and on a secondary thread print it with the guest-thread
identity (`guest_start` pc + thread index) and `std::exit` the process
with that code — loud and attributable, instead of a hang in the parent
waiting for an `exit` event that will never come. Converting `tl`
faults into fake worker exit-1 events is explicitly rejected: it would
disguise interpreter gaps as application errors and make W-gates
un-bisectable.

### 5.4 Step budget and global interpreter state under a second isolate

- `TL_MAX_STEPS` today resets per `run_interp()` invocation
  (`++steps` local) — per thread *and* per segment (every
  `run_guest_fn2` callback gets a fresh budget). A Worker creation
  therefore gets a fresh budget on its thread and does not consume the
  parent's. For bring-up bisection that is *usable* but must be stated
  wherever W-gate step counts are recorded: they are per-(thread,
  segment), not process totals (`agents-node/20` R7/M2.5).
- **WK5:** when the cumulative counter lands (20-M2.5), make it a
  single `_Atomic uint64` incremented from every guest thread (at
  interpreter rates contention is noise), and define budget-exceeded
  on a secondary thread per WK4 (process exit 124, labelled) — a
  spinning worker must consume the *same* total budget, or
  `TL_MAX_STEPS` stops bounding the run the moment npm-scale code
  spawns workers.
- **Lock audit (WK6, checklist not redesign):** no `tl` lock may be
  held across `run_guest_fn2`, a host call, or `pthread_join`. The
  suspects by construction: `g_threads_lock` (taken in create/join
  intercepts and in `guest_thread_entry`'s epilogue — never across
  `run_interp`), `g_imports_lock` (per-import-lookup, short),
  region-table lock inside `in_regions`/`add_region` (worker isolate
  creation hammers guest `mmap` — W1 is its stress test), and
  `pthread_once`'s global lock held across the guest init routine
  (`agents-node/20` R5; worker bootstrap runs `uv_once` guards on its
  thread while the parent may be inside another — same-thread nesting
  deadlocks today, cross-thread serializes correctly). Any new lock
  added by WK1/WK2 follows the same rule.
- **Diagnostics (WK7, cheap):** when >1 guest thread exists, prefix
  `TL_TRACE`/`TL_TRACE_IMPORTS` lines with the `ThreadCtx` index (from
  `tl_self_ctx`). Two isolates interleaving untagged traces is the
  fastest way to mis-bisect W1 hangs. Also: `MAX_REGIONS` (65536 at
  writing) and region add/remove (`agents-node/11` §7.4) must survive
  W5 churn — isolate dispose `munmap`s cage pages; stale regions both
  fake-validity and exhaust the table (20-R6).

### 5.5 Signals: nothing worker-specific, one inherited constraint

Worker threads inherit the creator's signal mask through host
`pthread_create` (1:1 threads make this free). Node's signal handling
lives on the main loop/environment only — JS signal listeners in a
worker are rejected by guest Node code, so `tl` needs no worker signal
path. The inherited constraint is `agents-node/03` §6.3 /
`agents-node/06` item 13: guest `sigaction` with guest handler pointers
must be virtualized process-wide before *any* isolate relies on
SIGSEGV-driven mechanisms (V8 stack guards, wasm traps) — with two
isolates the misdelivery surface doubles, but the fix remains the one
in 06-G3, not a worker feature. `tl`'s own fault handler is installed
process-wide; its jump buffer is `_Thread_local`, so a fault on the
worker thread at least lands in the right thread's guard.

## 6. Explicitly rejected designs

| Design | Why rejected |
|---|---|
| Fork + `exec tl-run <node>` per Worker (process per worker) | Breaks every identity the model depends on: shared guest heap (port queues, SAB backing stores, transferred ArrayBuffers are *pointers*), one fd table/pid (`agents-node/03` §4), one V8 sandbox reservation built once. Also re-pays full loader+snapshot cost per worker and still needs `child_process`-style exec interception (`agents-node/17` §5.3 G2) — the hardest unsolved piece — for zero benefit. Cluster is the process-based API and stays gated there, not here. |
| `tl`-side MessagePort: intercept `postMessage`/`uv_async_send`, queue or serialize host-side | Reimplements guest V8 structured clone + `MessagePortData/SiblingGroup` semantics in the host; detach/transfer/SAB-attach rules live in guest code and would silently diverge. The guest implementation is already thread-safe in-process; `tl`'s job is only to not break its substrate (§5). |
| OS pipe/socketpair per port, fd numbers in guest port objects | Describes a different runtime (browser process model / very old Node). Modern Node ports never touch fds; inventing a mapping layer adds a translation table for an identity that already holds. |
| Second loader pass / fresh image registry per isolate | Images (`node` Mach-O + deps) are loaded once; the worker thread executes the same guest text. Snapshot deserialize per isolate is guest `mmap`/memcpy work the loader already enables. A not-yet-loaded dylib `dlopen`ed inside a worker is the loader's general problem at that moment, identical to main-thread `dlopen`. |
| Converting `tl` faults on a worker thread into JS `error`/exit 1 | Hides interpreter gaps as application behaviour; destroys bisectability (WK4). Loud, labelled, process-fatal in v1. |
| Honouring `pthread_attr` by parsing its struct layout | ABI-fragile and unnecessary: the stack size only ever *enters* via `pthread_attr_setstacksize` calls `tl` can record (WK1). Layout parsing is a future trap if the SDK struct changes. |

## 7. Gate ladder (W0–W5)

Prerequisite: `agents-node/20` M4-class state (main isolate + bootstrap
+ loop + threadpool running; `agents-node/17` M3 `npm --version` green
is the natural home for this work, per its §7-M4 parking). Each Worker
creation re-deserializes a snapshot (~20–80 M guest instructions,
`agents-node/06` §6.1) — under the interpreter that is seconds, not a
hang. Timeouts are generous; a *hang* (no step progress, §7 bisect kit)
is the failure, and every gate runs ×3 identical.

Variables as in `agents-node/17` §7: `N` = pinned bottle `bin/node`.

| Gate | Command / fixture | Expected | Proves |
|---|---|---|---|
| **W0** substrate (no Node) | Extended guest-thread fixture (tests-src pattern): ×100 sequential `pthread_create` threads each touching a `thread_local`, a `pthread_key` with guest dtor, distinct `errno` values; one thread created with `pthread_attr_setstacksize(16 MiB)` recursing beyond 8 MiB; join all, exact totals, clean exit | Exact output, exit 0, no host crash at any thread exit | 11/12 TLS+keys lifetime, WK1 attr table + guest-stack sizing, WK2 `tl_self_ctx`. Failure here blocks W1 regardless of Node state |
| **W1** eval smoke (= `agents-node/17` §4 M4 probe, verbatim) | `tl-run "$N" -e 'const {Worker}=require("worker_threads");const w=new Worker("console.log(1)",{eval:true});w.on("online",()=>console.log("online"));w.on("exit",c=>console.log("exit",c))'` | `online`, `1`, `exit 0` in order, returns | Thread creation, second-isolate deserialize, worker bootstrap `console.log` to inherited fd, loop drain, parent `JoinThread`→`exit`. The gate this whole doc exists for |
| **W2b** ports without threads (run *with* W1; bisect partner) | `tl-run "$N" -e 'const {MessageChannel}=require("worker_threads");const {port1,port2}=new MessageChannel();port2.on("message",v=>{console.log("got",v);process.exit(0)});port1.postMessage({a:1})'` | `got [object Object]`-class line (or the object's inspected form), exits 0 | §3 queue+`uv_async`+structured clone with zero thread/isolate variables. W2b red + W1 green ⇒ port bug; W1 red ⇒ thread/isolate bug |
| **W2** echo round-trip | Eval worker: `parentPort.on('message',v=>parentPort.postMessage(v+1))`; parent posts `41`, prints reply, terminates cleanly; second probe transfers an `ArrayBuffer` (assert detached in sender, correct bytes in worker) and shares a `SharedArrayBuffer`+`Atomics` counter incremented from both sides to an exact total | `42`; detach/SAB assertions pass; exact counter | Both-direction ports across loops/threads, transfer semantics, §3 `09`-atomics under real parallelism |
| **W3** error / terminate / exit codes | (a) worker throws after `online` → parent `error` event + `exit 1`, parent prints a sentinel *after*; (b) infinite-loop worker + `terminate()` → `exit 1` within timeout, parent sentinel; (c) worker `process.exit(3)` → `exit 3`, parent alive | As stated, main process exit 0 for the driver scripts | §5.3 rows 1–3 incl. the WK3 verification (no host `_exit` from worker paths — a process death here with no JS `exit` event is the signature) |
| **W4** file worker + options | Fixture `worker.mjs`: prints `isMainThread`, `threadId`, `workerData`; spawned with `{workerData:{x:7}, resourceLimits:{stackSizeMb:16}}` and deep-recursion payload that needs >8 MiB guest stack; then 4 concurrent echo workers | `false`, id > 0, `7`; recursion succeeds (WK1) or fails cleanly as catchable `RangeError` — never a wrong-region fault | Options plumbing is guest; the stack probe is §5.1's acceptance. Concurrency smoke for WK6 lock audit |
| **W5** churn/stress | 20 sequential + 4×25 parallel W2-style workers in one process; ×3 runs | All exit events exact, returns, no cap diagnostics (`region registry full`, import-cap) in stderr | 11/12 drain-on-every-exit, `munmap`-on-dispose bookkeeping (WK7), no per-worker leak growth (RSS roughly flat after warm-up) |

Stretch (not gating): `BroadcastChannel` named-group fan-out (§3);
`worker.getHeapSnapshot()`; sequential nested worker (worker spawning a
worker — the model composes, `parentPort` chains are just more
entangled pairs; add as probe once W2 is green).

**Bisect kit if W1 hangs** (each step adds exactly one §2 layer):

```sh
TL_TRACE_IMPORTS=1 tl-run "$N" -e 'const {Worker}=require("worker_threads"); new Worker("console.log(1)",{eval:true}).on("exit",c=>console.log("exit",c))'
#   no pthread_create line            -> guest Worker ctor / uv_thread_create_ex path (§2.1-2 before StartThread)
#   pthread_create, no guest pc entry -> guest_thread_entry / TLS bootstrap on new thread (§5.2, W0)
#   pc progress in snapshot code, no "online" -> second-isolate deserialize / sandbox regions (06-G1), or stack_base_ (§5.1):
#        probe with resourceLimits:{stackSizeMb:4} (the default) to separate §5.1 from deserialize
#   "online" printed by worker, no exit -> loop drain / JoinThread on parent (§2.5), check parent is not blocked in join while worker posts (WK6)
#   process dies exactly at worker exit -> key/TLV dtor host passthrough (§5.2) until W0 is green
```

## 8. Work list for the integrator (WK1–WK7) and open risks

Prerequisites owned by sibling docs (gate W1 on them, do not duplicate):
guest-faithful `mmap` reservations incl. multi-isolate reuse
(`agents-node/06` G1), guest TLS + `pthread_key_*` virtualization +
`errno` cell (`agents-node/11`, `12`), LSE/exclusive atomics
(`agents-node/09`), guest `sigaction` virtualization if a W-gate hits
SEGV stack-guard paths (`agents-node/06` G3), cumulative step counter
(`agents-node/20` M2.5).

Worker-specific `tl` changes, in order:

| ID | Change | Gate |
|---|---|---|
| WK1 | `pthread_attr_setstacksize` side table (keyed by guest attr VA) → `ThreadCtx.stacksz`, clamped `[1 MiB, 64 MiB]`, consumed by `pthread_create`; `guest_thread_entry` allocates guest stack of that size (+ guard page). Host stack stays default. Trace what was requested vs granted under `TL_TRACE_IMPORTS` | W0, W4 |
| WK2 | `_Thread_local ThreadCtx *tl_self_ctx` set in `guest_thread_entry` + main setup; publish `ctx->host` before starting the host thread where possible (or tolerate the window explicitly); all per-thread lookups (TLS, errno, identity) via `tl_self_ctx`, never `g_threads` scans | W0, W1 |
| WK3 | Verify by W3 fixture whether worker `process.exit` can reach the libc `exit/_exit` intercept; if yes, route secondary-thread exits to the thread epilogue (code as retval), main thread unchanged | W3 |
| WK4 | `ThreadCtx.interp_rc` from `run_interp()`; secondary-thread 124/126/139 ⇒ labelled process exit (`guest thread <idx> start=<pc> rc=<n>`), never silent hang, never fake JS error | W1–W5 diagnostics |
| WK5 | Cumulative `_Atomic` step counter across threads (with 20-M2.5); document per-thread semantics until it lands | W4/W5 counts |
| WK6 | Lock audit per §5.4 checklist: no `tl` lock across guest calls/host calls/`pthread_join`; fix any found | W4 |
| WK7 | (`region_remove` per `agents-node/11` §7.4 if not already landed) + thread-tagged trace lines when >1 guest thread | W5 |

**Deliberately not in the work list:** any `Worker`/`MessagePort`/
`uv_async_send` intercept in `host_call_dispatch`; no port fds; no
per-worker loader; no worker cap (native Node imposes none — resource
exhaustion surfaces through the existing loud region/import caps).

Open risks / fixture-checks:

1. **Version drift:** §2/§3 mechanisms are v22.14-verified; the pinned
   bottle (v26-class per `agents-node/17`) must be re-checked at W0
   (`nm`/strings on the guest binary for `uv_thread_create_ex`,
   `MessagePort`/`SiblingGroup` symbols; behaviour probes W1/W2b decide
   over source reading).
2. **`stack_base_` vs future engines:** WK1 keeps guest `SP` on the
   `tl` guest stack. A JIT/block-cache that executes guest code on a
   host stack must preserve the guest-SP illusion or §5.1 silently
   returns — record this constraint where agents-next/33's successor
   spec will look.
3. **Inspector:** `--inspect`/`--inspect-port` with workers (shadow
   inspector sessions cross-isolate) is out of scope; if a user passes
   it, fail loudly at the inspector binding rather than half-working.
   Native addons (`.node` `dlopen` inside a worker) are the loader's
   general gap, not a worker gap.
4. **`terminate()` latency:** termination is only noticed at guest-V8
   check points, at interpreter speed, and not during blocking host
   calls (§5.3). W3(b) timeouts must reflect slow, not stuck
   (step-progress check via the §7 kit distinguishes them).
5. **Unbounded workers:** guest code can spawn workers until regions/
   memory caps trip — loud cap failure (20-R6) is the v1 answer; a
   friendly `ERR_WORKER_INIT_FAILED` mapping belongs to a later polish
   pass once caps are always loud.

## 9. References

- Node.js v22.14.0: `src/node_worker.cc` (`Worker::New/StartThread/Run`,
  `WorkerThreadData`, `Worker::StopThread/Exit/JoinThread`),
  `src/node_worker.h` (default `stack_size_`), `src/node_messaging.cc`
  (`MessagePort`, `MessagePortData`, `SiblingGroup`, `Message::
  Serialize/Deserialize`, `MessageChannel`, `BroadcastChannel`),
  `lib/internal/worker.js`, `lib/internal/main/worker_thread.js`.
- libuv (Darwin/POSIX): `uv_thread_create_ex` (`UV_THREAD_HAS_STACK_SIZE`
  → `pthread_attr_setstacksize`), `uv_async_send` wake mechanics
  (`EVFILT_USER` kqueue, pipe fallback) — shapes per
  `agents-node/03` §3.1.
- This repo: `README.md` (guest `pthread_create` status),
  `agents-node/17-npm-cli.md` §4/§7 (Worker deferred post-`--version`;
  M4 probe → W1), `agents-node/06-v8-startup.md` (sandbox/snapshot/
  platform per-process state), `agents-node/03-libuv-init.md`
  (identity forwarding), `agents-node/09-atomics.md` (guest atomics
  backing port/mutex fast paths), `agents-node/11-tls.md` +
  `12-pthread-keys.md` (per-thread TLS/key lifetime, `tl_self_ctx`),
  `agents-node/20-integration-plan.md` (M-gates, R5/R6/R7 risks),
  `src/tl.c` (`pthread_create/join/detach/self/equal/exit` intercepts,
  `guest_thread_entry`, `_Thread_local Cpu`).
