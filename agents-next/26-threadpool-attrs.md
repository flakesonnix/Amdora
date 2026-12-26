# 26 — Guest `pthread_create` attr handling under tl: translate the fields, never pass the struct

| | |
|---|---|
| Agent | 26/50 — `pthread_attr` spec |
| Owns | What tl does with the `attr` argument of guest `pthread_create`, and with the `pthread_attr_*` setters/getters that build it. Today: ignored. This spec chooses the replacement, its limits, and its gates. **No new thread model: 1 guest thread = 1 host pthread + 1 tl-allocated guest stack, as today.** |
| Inputs | `src/tl.c` by name (line numbers drift under parallel agents): `host_call_dispatch` (`pthread_create/join/detach/self/equal/exit` intercepts, generic host-call fallthrough), `ThreadCtx`, `guest_thread_entry`; `agents/09-threads-signals.md` §4.5/§6 (mirror design, guest≠host stacks); `agents-next/42-worker-threads.md` §4/§5.1 (WK1 — superseded in one detail, §7); `agents-node/10-mutex-condvar.md` §1.1 (`pthread_attr_t` is 64 B, `__sig`+56 opaque bytes, same public size arm64/x86_64); `agents-node/17-npm-cli.md` §4, `agents-node/06-v8-startup.md` §9/G8 |
| Output | This design. No code in this document's diff. Implementation sketch §5, gates §8. |

**Decision in one paragraph:** intercept the attr setters/getters into a
host-side mirror keyed by guest attr VA, **and** forward each call to the host
function so the guest struct stays a canonical host-encoded `pthread_attr_t`
exactly as it is today; at `pthread_create`, snapshot the mirror (falling back
to decoding the guest struct through the host's own getters when there is no
mirror — the struct-assignment copy case), then build a *fresh* host attr
carrying only `detachstate`, and record `stacksize`/`guardsize` on
`ThreadCtx` for tl's own guest-stack allocation in `guest_thread_entry`.
The guest attr pointer is never handed to a host `pthread_create`. Parsing
the opaque struct bytes directly is rejected (§4).

---

## 1. Where we are (verified in `src/tl.c`)

- `pthread_create` intercept: reads `attr` (`x1`) only to print
  `attr %#llx ignored (host defaults used)` under `TL_TRACE_IMPORTS`. It
  links a fresh `ThreadCtx{guest_start=x2, arg=x3}` under `g_threads_lock`
  and calls host `pthread_create(&ht, NULL, guest_thread_entry, ctx)` —
  NULL attr, so host defaults for stack size and detach state.
- `ThreadCtx` has no stack fields: `{host, guest_start, arg, retval,
  detached, next}`.
- `guest_thread_entry`: `mmap`s a hardcoded 8 MiB guest stack + one
  0x1000 guard page (`mprotect(PROT_NONE)`), registers it, sets guest
  `sp`/`pc`/`x0`/`x30=0`, runs `run_interp()`, and `munmap`s
  `stacksz+0x1000` unconditionally. Detached bookkeeping comes only from
  an explicit `pthread_detach` intercept setting `ctx->detached`
  (`guest_thread_entry` frees/removes the ctx at exit iff set).
- Every other `pthread_attr_*` import is **not** intercepted, so it hits
  the generic host-call fallthrough: the real x86_64 libSystem setter
  runs with the guest VA as its argument and writes a **host-encoded**
  attr struct into guest memory. That is why things work at all today —
  and it is an implicit coupling, not a design (§3).

Two stacks must not be conflated (agents/09 §6.3, agents-next/42 §4): the
**host stack** runs tl's interpreter loop on the host pthread; the
**guest stack** is the `mmap` region guest `SP` walks and guest/V8 stack
limits are computed from. A guest `stacksize` is a statement about the
guest stack. Applying it to the host pthread answers the wrong question.

## 2. The fields, and what each one must become under tl

| Field (setter/getter) | POSIX/Darwin values | tl meaning | Tier |
|---|---|---|---|
| `stacksize` (`pthread_attr_setstacksize`/`getstacksize`) | bytes; `< PTHREAD_STACK_MIN` → `EINVAL` | **Guest** stack extent in `guest_thread_entry`. Guest code (Node `Worker`, V8) derives its stack limit from the *requested* size, so the allocation must be ≥ requested (§6.1/§6.2). Host stack: untouched in v1 (§5). | 1 — honour |
| `detachstate` (`…_setdetachstate`/`getdetachstate`) | `PTHREAD_CREATE_JOINABLE`=0, `PTHREAD_CREATE_DETACHED`=1 | Both: fresh host attr for the host pthread **and** `ctx->detached` preset before host create, so the existing free-at-exit epilogue and join semantics (`pthread_join` on a detached thread → host `EINVAL`) are right from birth. | 1 — honour |
| `guardsize` (`…_setguardsize`/`getguardsize`) | bytes | Guest-stack guard pages below the allocation in `guest_thread_entry`: `round_up_page(max(guardsize, 0x1000))`, capped (§5). Also set on the fresh host attr, best-effort. Guest code does not model its limit from guardsize, so clamping here only changes fault loudness. | 1 — honour (guest side) |
| `stack`/`stackaddr` (`…_setstack`, `…_setstackaddr`) | caller-supplied buffer+size | **Not honoured in v1.** Use the `stacksize` half for sizing, tl allocates its own stack, log once per attr VA. Honouring it means using a guest buffer as the guest stack, never `munmap`ing it, validating alignment/region — a phase-2 item (§9). Never let it reach a host attr (§3, option A hazard). | 2 — record, log, diverge |
| `scope`, `inheritsched`, `schedpolicy`, `schedparam` | mostly advisory on Darwin | Record, log if non-default, ignore. Darwin has no real `PTHREAD_SCOPE_PROCESS` scheduling to honour. | 2 — record only |
| QoS class (`pthread_attr_set_qos_class_np`/`get…`, Darwin extension) | `QOS_CLASS_*` enum, no pointers | Optional tier-1.5: record and apply to the fresh host attr (same API exists on host libSystem). Cheap because the value is a plain enum, unlike the struct fields above. Include only if the T0 import inventory (§8) shows it in the target binaries. | 1.5 — if present |

Defaults when `attr == NULL`, no mirror exists, and the struct does not
decode: today's behaviour exactly — joinable, 8 MiB guest stack, one
guard page — except the trace line now states the resolved fields (§5).

## 3. Options considered

### Option A — Pass the guest attr pointer straight to host `pthread_create`

Replace `NULL` with `attr`. Temptingly small, and it "works" today only
because unintercepted setters left a host-encoded struct in guest memory.

- ❌ Applies `stacksize` to the **host** stack; the guest stack stays
  hardcoded 8 MiB, so the Node Worker failure in agents-next/42 §5.1
  (V8 `stack_base_` below the allocation for `stackSizeMb > 8`) is
  untouched. This is the main bug this spec exists to fix.
- ❌ `setstackaddr` in a passed-through attr makes the host thread run
  tl's interpreter on a guest-supplied buffer as its host stack —
  conflating the two stacks and corrupting both on any nested callback.
- ❌ `detachstate` would take effect on the host thread while
  `ctx->detached` stays 0: the epilogue never frees the ctx (leak, not
  crash — the stack `munmap` is unconditional — but a detached-by-attr
  thread also stays joinable in tl's list forever).
- ❌ Silently breaks the day any attr byte is produced by guest code
  itself (struct assignment from a guest-built template, a future
  guest-libSystem personality) instead of by a forwarded setter.

### Option B — Parse the opaque struct at `pthread_create`, build a fresh host attr

Read `stacksize`/`detachstate`/`guardsize` out of the 64-byte guest
`pthread_attr_t` (`__sig` + 56 opaque bytes) at offsets reverse-
engineered from libpthread, then apply §2's translation.

- ❌ The opaque layout is private, undocumented, and a libpthread
  internal: offsets must be re-probed per macOS version, and differ
  between the x86_64 host build and the arm64 guest build whose layout
  the guest ABI nominally carries. (`sizeof` is 64 on both —
  agents-node/10 §1.1 — but field packing inside the opaque tail is
  not a public contract.)
- ❌ Which encoding is even in the bytes depends on who wrote them
  (host-encoded today via fallthrough; arm64-encoded if guest code ever
  builds one) — the parser cannot tell.
- ✅ Single touch-point; handles copied/reused attrs for free.
- Verdict: **byte-offset parsing rejected.** But note the useful kernel
  inside B: decoding through the host's own *getter functions* instead
  of offsets needs no private layout knowledge — it is retained as the
  fallback path in the recommended hybrid (§5), valid under today's
  documented assumption that guest attr bytes are host-encoded because
  every setter routes through tl's host binding.

### Option C — Intercept setters/getters into a host-side mirror only

Intercept `pthread_attr_init/destroy/set*/get*`, record fields in a
table keyed by guest attr VA, never call the host functions. Read only
the mirror in `pthread_create` (this is agents/09 §4.5's strategy).

- ✅ No opaque-layout knowledge anywhere; fields are captured at the
  exact moment guest code states them, with the exact values.
- ✅ Guest-stack sizing and detach bookkeeping are tl-private, so the
  two-stacks separation is enforced by construction.
- ❌ If `init` is intercepted and not forwarded, guest memory holds
  whatever bytes the guest had — zero/garbage — instead of a valid
  attr. Guest code that struct-copies an attr (`attr2 = attr1`), or
  reads it back outside the getters, then operates on garbage; and a
  mirror miss in `pthread_create` has nothing sound to fall back to.
- ❌ Validation (`EINVAL` below `PTHREAD_STACK_MIN`, etc.) must be
  reimplemented per setter instead of inherited from libSystem.

### Option D — Hybrid: mirror + forward (recommended)

For every intercepted setter/getter: forward to the host function on the
guest pointer (canonical host-encoded bytes in guest memory, host-validated
return codes — identical to today), and on success (`rc == 0`) update the
mirror. `pthread_create` snapshots the mirror; on a miss it decodes via
host getters; on decode failure it uses defaults and logs. Fresh host
attr carries `detachstate` (and optionally QoS); `stacksize`/`guardsize`
go to `ThreadCtx` for the guest-stack allocation. Sketch in §5.

- ✅ Everything C has, plus: struct copies still carry a valid
  host-encoded attr, recoverable by the getter-decode fallback;
  validation/defaults are libSystem's own; a missed intercept degrades
  to today's behaviour instead of garbage.
- ✅ `stackaddr` can never leak into a host attr — the fresh host attr
  is built field-by-field from the mirror, the guest pointer is never
  passed through.
- Cost: a small locked table and ~8 new intercept arms in
  `host_call_dispatch`, following the existing `pthread_create` pattern.
  Ops happen only at thread creation — negligible against interpreted
  instruction counts.

| Criterion | A pass-through | B byte-parse | C mirror-only | D hybrid |
|---|---|---|---|---|
| Guest stack honours `stacksize` | ❌ | ✅ | ✅ | ✅ |
| Detach bookkeeping correct | ❌ (host only) | ✅ | ✅ | ✅ |
| `setstackaddr` safe | ❌ dangerous | ✅ | ✅ | ✅ |
| Attr struct-copy survives | ✅* | ✅ | ❌ | ✅ (getter decode) |
| Opaque-layout knowledge | none | per-OS offsets | none | none |
| Validation/defaults | libSystem | reimplement | reimplement | libSystem |
| Missed-intercept behaviour | today | wrong fields | garbage struct | today |

\* only while the bytes remain host-encoded.

## 4. Why not parse — one more paragraph, because it will be asked

The guest and host are both Darwin LP64, so it is *tempting* to treat
the 64-byte attr as a shared struct and either forward it (A) or parse
it (B). Both confuse "same `sizeof`" with "same encoding". The opaque
tail is written by whichever libSystem build executed the setter; under
tl today that is always the host x86_64 build, which is an artefact of
the fallthrough, not an ABI promise — agents-next/42 already rejected
layout parsing for the Worker stack size on exactly this ground, and
this spec generalises that call. The host getters are the supported
decoder for host-encoded bytes; the mirror is the supported record of
guest intent. Byte offsets would be a third, worse source of truth.

## 5. Implementation sketch (for the implementer; no code in this diff)

All in `src/tl.c`, following existing patterns (`g_threads_lock`,
`thread_map_remove_locked`, the `pthread_once` shadow-table precedent).

**Mirror table.** `struct TlAttr { uint64_t va; uint64_t stacksize;
uint64_t guardsize; uint64_t stackaddr; int detachstate; int has_stack,
has_stackaddr; int qos_class; unsigned unsupported_mask; }` in a dynamic
array under its own mutex `g_attr_lock` (never held across a host call or
guest handler — snapshot-and-release, as `g_threads_lock` already
requires around `pthread_join`). Cap at 1024 live entries; on overflow,
forward-only + one log line (degrades to getter decode, still correct).

**Seeding defaults.** At first use, probe a scratch host attr
(`pthread_attr_init` + getters on a host allocation) once to learn the
host defaults (`stacksize`, `guardsize`, detachstate) — no hardcoded
Darwin numbers. `pthread_attr_init` intercept: forward, then seed the
entry from host getters on the guest pointer. A setter seen before any
`init` (non-conforming but cheap to survive) creates an entry seeded
with the probed defaults.

**Intercepted arms** (in `host_call_dispatch`, before the generic
fallthrough, same `cpu.x[0]=rc; cpu.pc=strip_pac(cpu.x[30])` return
shape): `pthread_attr_init`, `pthread_attr_destroy`,
`pthread_attr_setstacksize`, `pthread_attr_getstacksize`,
`pthread_attr_setdetachstate`, `pthread_attr_getdetachstate`,
`pthread_attr_setguardsize`, `pthread_attr_getguardsize`,
`pthread_attr_setstack`, `pthread_attr_getstack` (if imported),
`pthread_attr_setstackaddr` (if imported),
`pthread_attr_setscope`/`getscope`, `…_setinheritsched`,
`…_setschedpolicy`, `…_setschedparam` (record+log tier),
`pthread_attr_set_qos_class_np`/`get_qos_class_np` (tier 1.5, §2).
Setters: forward first; mirror-update only on `rc == 0`. Getters:
answer from the mirror when present (still forward? No — a forwarded
getter would read the canonical bytes and agree; answering from the
mirror avoids a host call, but forwarding is simpler and self-healing
if the mirror drifted. Spec choice: **mirror-first, forward on miss**,
so the hot correctness path never depends on guest bytes).
`destroy`: forward, then remove the entry.

**`pthread_create` consumption.** Snapshot under lock; **retain** the
entry until `destroy` — POSIX permits reusing one attr for multiple
creates, so agents-next/42 WK1's "consumed and cleared" is superseded
here (deviation noted in §7). On miss with `attr != 0`: decode via host
getters into a snapshot (validate ranges; decode failure →
defaults + log `attr without mirror and undecodable`). Then:

- `ThreadCtx` gains `uint64_t guest_stack_size; uint64_t guard_size;`
  (effective values, post-clamp) and `detached` preset from the snapshot.
- Build a fresh host attr: `init`, `setdetachstate(detach)`,
  `setguardsize(guard)` best-effort, QoS if recorded. **No stacksize,
  no stackaddr** — host stack stays default-sized in v1 (§2; the
  interpreter loop is iterative, its host depth is independent of guest
  stack depth, and a small guest request must not shrink the host stack
  under the interpreter — cf. agents-node/17 §4 gap 1).
- Host `pthread_create` with the fresh attr; destroy it immediately
  after (host copies at create). On failure: remove+free the ctx (the
  current code leaks it on this path — fix while here), return `rc`.
  Write `*thread` only on success, as today.

**`guest_thread_entry` sizing.** `stacksz = ctx->guest_stack_size ?:
8 MiB`; `guard = ctx->guard_size` page-rounded, minimum one page,
maximum 1 MiB (larger requests clamp + log — guard size is not
guest-modelled, §2). `mmap(stacksz + guard)`, `mprotect` the bottom
`guard` bytes, and `munmap` with the **total** — store the total on the
ctx at allocation; the current hardcoded `stacksz+0x1000` at both sites
must become that stored value.

**Clamps for `stacksize`** (guest side): effective =
`round_up_page(max(requested, 1 MiB))`. The 1 MiB floor *exceeds* small
requests — the safe direction, since guest stack-limit arithmetic
(§6) assumes `requested` bytes exist; extra slack is invisible to it.
Ceiling 1 GiB: above it, fail the create with `EAGAIN` + loud log rather
than silently allocating less than requested (an undersized stack is
the §6.1 corruption, a failed create is a clean error). Setter-level
validation (`< PTHREAD_STACK_MIN` → `EINVAL`) comes free from forwarding.

**Logging.** Replace the blanket "attr ignored" line with, under
`TL_TRACE_IMPORTS`: resolved snapshot + provenance
(`src=mirror|getters|default`), and a once-per-VA warning when tier-2
fields are set (`setstack ignored: tl stack used`, policy/scope noted).
Counters optional; the trace line is the debugging surface (§8).

## 6. Impact on libuv threadpool and V8 worker threads

### 6.1 libuv threadpool

The pool (default 4 threads, `UV_THREADPOOL_SIZE`; first spawned lazily
on first `uv_queue_work` — `fs.promises`, DNS, crypto offload) is Node's
first real thread consumer under tl (agents-node/17 gate M3). Its POSIX
spawn path (`uv_thread_create_ex`) does: `pthread_attr_init`, optional
`pthread_attr_setstacksize` **only** when the caller passed
`UV_THREAD_HAS_STACK_SIZE`, `pthread_create`, `pthread_attr_destroy`.
Under this spec:

- **Default pool (no stack-size flag):** mirror holds the probed host
  defaults → guest stack stays 8 MiB, joinable, exactly today's shape.
  The attr-learned detachstate is applied to both host pthread and
  `ctx->detached`, closing today's latent leak if the pinned libuv
  creates pool threads detached (ctx never freed at exit, host thread
  never reaped — survivable for a 4-thread pool, a slow leak under
  churn). If the pinned libuv creates them joinable and joins at loop
  close, that path is unchanged and must not regress (gate T6).
  *Verify which, against the pinned bottle's libuv, via the T0/T6
  traces before assuming either — this spec deliberately does not
  guess libuv internals.*
- **Pool with explicit stack size** (embedders, `UV_THREAD_HAS_STACK_SIZE`):
  honoured on the guest stack; pool threads' work functions
  (interpreted guest callbacks) get the modelled depth.
- Pool completions post via `uv_async` to the owning loop (`wq_async`) —
  attr handling touches none of that; a pool hang at M3 remains a
  wakeup bug, not an attr bug (agents-node/17 §4 gate consequence).

### 6.2 V8 platform threads

V8's platform (`base::Thread` under `MultiIsolatePlatform`) spawns
foreground/background task-runner, compiler, and GC threads at isolate
creation — needed from `node -e 'console.log(1)'` onward
(agents-node/17 §4, gate M2). Its spawn path builds an attr
(`init`, `setstacksize` when the thread options carry a size,
detachstate joinable) and joins on shutdown. Under this spec:

- Explicit sizes are honoured on the **guest** stack, which is where
  V8's stack-limit checks read guest `SP` — the §6.1-worker invariant
  (allocation ⊇ requested) now holds for platform threads too, closing
  the scatter-error class where a >8 MiB request silently placed the
  modelled stack base inside an unrelated mapping.
- Small explicit sizes (sub-MiB platform threads) are floored to 1 MiB
  guest stacks (§5): slack in the safe direction, VA cost is lazy pages.
- Joinable-by-attr is restored to both host and tl bookkeeping, so
  platform shutdown joins and ctx/stack reclamation pair up under churn
  (background-compile threads are created/destroyed pervasively in long
  builds — the leak that matters here is per-thread, cumulative).
- `guardsize`: V8 manages its own guard pages for wasm/sandbox regions
  via `mmap`, not pthread guardsize; expected impact nil, tier-1
  handling is for correctness completeness, not a V8 dependency.

### 6.3 Node `worker_threads.Worker` (cross-reference)

`Worker::StartThread` → `uv_thread_create_ex(UV_THREAD_HAS_STACK_SIZE,
stackSizeMb)` → guest `pthread_attr_setstacksize` → intercepted
`pthread_create` — the exact chain in agents-next/42 §2/§5.1. This spec
is that doc's WK1, with two refinements: (a) mirror retained until
`destroy`, not consumed at create (attr reuse is legal); (b) the
struct-copy case is covered by getter decode, so a future libuv/V8
that copies the attr before creating still gets its stack size.
WK1's host-stack stance (keep host default) is adopted unchanged.

## 7. Deviations from prior docs (explicit)

| Prior claim | This spec | Why |
|---|---|---|
| agents-next/42 WK1: side table "consumed and cleared by the following `pthread_create`" | Retained until `pthread_attr_destroy` | POSIX allows attr reuse across creates; clearing breaks the second create silently. Libuv's init→set→create→destroy pattern works under both. |
| agents-node/06 G8: "Pass requested stack size to host `pthread_attr`" | Requested size goes to the **guest** stack; host attr carries detachstate only | Two-stacks separation (agents/09 §6.3, agents-next/42 §4). Passing it to the host pthread fixes nothing guest-visible and risks interpreter starvation on small requests. |
| agents/09 §4.5: mirror keyed by attr VA, defaults 8 MiB/joinable | Mirror keyed by VA, but defaults **probed from the host** at first use, and setters also forwarded | Probed defaults track the host OS instead of a hardcoded guess; forwarding keeps guest bytes canonical for the copy case. |

## 8. Verification gates

- **T0 — inventory first.** `tl-list-imports "$NODE" | grep pthread_attr`
  on the pinned bottle: implement exactly the tier-1 arms present
  (plus tier-1.5 QoS iff listed). If libuv/V8 turn out to use only
  `init/setstacksize/setdetachstate/destroy`, the table still lands —
  it is the *create-time* semantics that matter, not the arm count.
- **T1 — fixture round-trip (tests-src pattern).** Guest C program:
  init → set/get stacksize (16 MiB), detachstate, guardsize (64 KiB) →
  create a thread that recurses past 8 MiB of guest stack (touching a
  page per frame), join, exact retval. Then detached-via-attr: thread
  exits cleanly, subsequent guest `pthread_join` returns `EINVAL`,
  ×200 churn with clean process exit (ctx/stack reclamation, no leak
  crash, RSS roughly flat).
- **T2 — struct copy.** `attr2 = attr1` in guest code, create from
  `attr2`: honours size/detach via getter decode (mirror miss logged).
  This gate is what justifies forwarding in option D.
- **T3 — attr reuse.** One attr, two sequential creates (and two
  concurrent): both threads get the modelled stack. Regression gate
  for the §7 deviation from 42-WK1.
- **T4 — invalid inputs.** `setstacksize(4096)` → `EINVAL`, mirror
  unchanged (create uses prior/default). `setstacksize(64 GiB)` →
  setter accepts (host), create fails `EAGAIN` + log, no `*thread`
  written, process alive. `setstack(buf, size)` → thread runs on a tl
  stack, warning logged once, join returns correctly (documented
  divergence, §9).
- **T5 — V8 smoke.** `tl-run "$N" -e 'console.log(1)'`
  (agents-node/17 M2): background threads created and joined at exit;
  `TL_TRACE_IMPORTS=1` shows resolved attr lines for V8's creates,
  exit clean.
- **T6 — libuv pool.** `fs.promises.stat` probe (M3): pool threads
  spawned with default attr path, completions post back, loop drains
  and exits. Trace confirms which detachstate the pinned libuv uses
  (§6.1 open point) — record the answer in this file's successor.
- **T7 — Worker deep stack.** agents-next/42 W4 probe:
  `resourceLimits:{stackSizeMb:16}` + >8 MiB recursion in worker →
  succeeds, or fails as catchable `RangeError` — never a wrong-region
  fault. This gate closes §6.1's failure mode end-to-end.

## 9. Risks and open questions

1. **Getter-decode assumption.** The fallback (§5) is sound only while
   guest attr bytes are host-encoded — true today because every setter
   is tl-forwarded to host libSystem. If a future personality loads a
   guest libSystem, the decode misreads silently. Mitigation: the
   mirror-miss log line makes the case visible in traces; revisit when
   a guest-libSystem personality exists. Byte-parsing (option B) would
   have the same problem worse.
2. **VA-reuse staleness.** An attr whose owner never calls `destroy`
   leaves a mirror entry; a new attr later allocated at the same VA
   and used via setters gets its entry overwritten field-by-field —
   un-set fields could inherit the stale entry's values rather than
   defaults. Bound: `init` intercept resets unconditionally (conforming
   code always inits; libuv/V8 do). A setter-first attr with no init is
   already non-conforming; document, don't solve.
3. **Host-stack exhaustion is out of scope but adjacent.** Keeping the
   host stack at default (v1) relies on the dispatch loop staying
   iterative and nested guest-callback depth staying bounded. If
   host-crash-with-no-guest-PC reports appear under deep guest→host→guest
   nesting, the follow-up is a *host-side* floor (e.g. host stacksize =
   `max(default, min(requested, 64 MiB))` on the fresh attr) — a
   separate, evidence-driven change, not part of this spec.
4. **`setstack` honoured (phase 2).** Requires: guest buffer used as
   guest stack, size from the `stack`>`stacksize` field, no `munmap`,
   region-registry validation, and care that the creating thread may
   free the buffer while the new thread runs (POSIX places that burden
   on the caller — libuv/V8 never use it; hence tier-2).
5. **Scheduling/QoS divergence is permanent-ish.** Darwin gives tl
   little real priority control to offer a guest; recorded-and-ignored
   is the honest terminal state unless QoS (§2 tier 1.5) proves
   observable in traces.

## 10. Summary of the change surface

One file (`src/tl.c`): the `TlAttr` mirror + `g_attr_lock`; intercept
arms for the tier-1 (and present tier-1.5/2) `pthread_attr_*` symbols;
two new `ThreadCtx` fields; fresh-host-attr construction and snapshot
resolution in the `pthread_create` arm (replacing the "attr ignored"
trace line); total-size bookkeeping in `guest_thread_entry`. No loader,
interpreter, or ABI changes. Acceptance = gates T0–T7, with T1/T2/T3
proving the mechanism on fixtures before any Node binary is involved.
