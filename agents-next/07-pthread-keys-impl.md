# 07 — Implementation spec: Tier E `pthread_key_create/getspecific/setspecific/delete` (+ drain at guest-thread exit)

| | |
|---|---|
| Agent | 07/50 — `agents-next`, pthread keys implementation |
| Owns | One change, all in `src/tl.c`: intercept the four `pthread_key_*` entry points in `host_call_dispatch`, back them with a `tl`-owned 512-slot key table + per-`ThreadCtx` values, rewrite the `pthread_exit` intercept, and drain guest destructors (max 4 passes) at every guest-thread exit point. Plus one test guest and one `Makefile` line. **No new host `pthread_key_*` call, no new file in `src/`.** |
| Reference | `agents-node/12-pthread-keys.md` (design + failure analysis; §1–§9 there). This spec is the buildable subset, re-grounded on the current `src/tl.c` — where it differs from node/12 it says so (§2 table, §3 embedding decision, §6 TLV ordering). |
| Inputs (verified in tree) | `src/tl.c`: `_Thread_local Cpu cpu` (`:263`), `ThreadCtx` + `g_threads` (`:687–694`), atexit block + `run_guest_fn2/run_guest_handler` (`:868–909`), TLV dtors (`:939–947`, `:1006–1012`, drains at `:2304`, `:2727`), pthread intercepts (`:1096–1135`), `run_interp` (`:1222`, `pc==0` break `:1227`), `guest_thread_entry` (`:2290–2313`), `run_mode` main setup (`:2695–2727`). Darwin constants checked against the host SDK: `PTHREAD_KEYS_MAX 512`, `PTHREAD_DESTRUCTOR_ITERATIONS 4` (`usr/include/limits.h:112–113`), `pthread_key_t` = `unsigned long` (8 B). Line numbers drift — anchors are by symbol. |

**Verdict up front:**

1. Today a guest `pthread_key_create(&k, dtor)` falls through `host_call_dispatch`
   to the generic host call and registers an **arm64 code address with host
   libpthread as an x86_64 destructor** — a deferred `SIGSEGV/SIGILL` at host
   thread exit, far from the cause (node/12 §1). Guest-visible key numbers are
   also drawn from the host pool shared with libSystem/libdispatch/Foundation.
2. Fix is Tier E emulation, same tier as `atexit`/`__cxa_atexit` (`:868`
   comment: *"never register guest fns with host"*), `pthread_once`
   (`:1013`), and the `qsort`/`bsearch` comparators (`:911`, `:1033–1048`):
   `tl` owns the key space and the values; guest destructors are invoked only
   by `tl`, via `run_guest_handler()` (`:894`), at `tl`-controlled exit points.
3. `pthread_exit` (`:1135`, currently one line calling host `pthread_exit`)
   must be rewritten in the same patch — as-is it bypasses the epilogue where
   the drain lives (§5).
4. The drain composes with the since-landed TLV drain (`drain_tlv_dtors`,
   `:942`): order is **atexit (main only) → TLV dtors → pthread-key dtors →
   TLV dtors once more** (§6.1). Node/12 predates the TLV drain landing.

**Assumption (one line):** Darwin constants govern (guest is arm64 Darwin);
`512` slots and `4` drain passes are the constants, not tunables.

---

## 1. Scope and non-goals

In scope — exactly this surface:

- `pthread_key_create(pthread_key_t*, void (*)(void*))`,
  `pthread_key_delete(pthread_key_t)`, `pthread_setspecific(pthread_key_t, const void*)`,
  `pthread_getspecific(pthread_key_t)` — intercepted by name in
  `host_call_dispatch`.
- The `pthread_exit` rewrite (§5) needed to reach the drain epilogue.
- `_Thread_local ThreadCtx *tl_self_ctx` + `_Thread_local int tl_nested_depth`
  (§4) — the O(1) current-context and nesting primitives the drain needs;
  they also serve later agents (node/42 WK2) but are justified by keys alone.

Out of scope, unchanged:

- Guest `_Thread_local` variables / `__tlv_bootstrap` (`:1002`) and guest
  `__cxa_thread_atexit` (`:1006`, already intercepted into the
  `tls_tlv_dtors` list, `:940–947`) — different mechanism, different owner.
  This spec only fixes their *ordering* against key dtors (§6.1) and must not
  bridge the two lists.
- Host-side `__cxa_thread_atexit`, Foundation/libdispatch key use: stay
  host-side on host keys (§8). `tl`'s table is a separate namespace.
- `pthread_cancel` (no intercept today) and `fork` (no intercept today):
  when they land, cancel calls `tl_drain_thread_keys(tl_cur_ctx())` from its
  cleanup handler and fork inherits main-thread values — noted for those
  agents, not solved here (node/12 §7).

## 2. Current state in `src/tl.c` (verified)

| Fact | Anchor |
|---|---|
| Guest CPU is one `static _Thread_local Cpu cpu` — each host(=guest) thread already has its own; nested guest calls swap it by `memcpy` | `:263`; `run_guest_fn2` `:883–893` (save `:885`, zero, handler-stack `sp`, `pc=fn`, `x[30]=0`, `run_interp`, restore `:891`) |
| Per-host-thread 8 MiB handler stack, lazily `mmap`'d; destructors/atexit/`pthread_once` bodies all run on it via `run_guest_handler` | `g_handler_stack :872`, `ensure_handler_stack :877–882`, `run_guest_handler :894` |
| `ThreadCtx {host, guest_start, arg, retval, detached, next}` on `g_threads` under `g_threads_lock`; **no per-thread values today** | `:687–694` |
| `pthread_create` intercept: `calloc` ctx, link under lock, host `pthread_create(guest_thread_entry)`, **then** store `ctx->host` (`:1104`) — a fast-starting thread can run before `host` is published; `*tid` written with host `pthread_t` | `:1096–1107` |
| `pthread_join` intercept: host join, write retval to guest, unlink + `free(found)` | `:1108–1122` |
| `pthread_detach` sets `ctx->detached` under lock | `:1123–1132` |
| `pthread_self/equal` are host-identity passthroughs | `:1133–1134` |
| `pthread_exit` intercept is the single line `pthread_exit((void*)(uintptr_t)cpu.x[0]);` — host exit mid-dispatch, no `return`, epilogue never runs | `:1135` |
| `exit` intercept: `drain_atexit_filtered(0)`, `fflush(NULL)`, host `_exit(code)`; `_exit/_Exit` pass straight through | `:1086–1092` |
| `run_interp()` breaks at top of loop when `pc==0` (`:1227`); a normal guest return targets `LR=0` | `:1222–1227` |
| `guest_thread_entry` epilogue: `retval=cpu.x[0]` (`:2303`) → `drain_tlv_dtors()` (`:2304`) → detached bookkeeping under `g_threads_lock` → `munmap` guest stack → `free(ctx)` if detached → return retval to host join | `:2290–2313` |
| Main: `memset(&cpu)` (`:2695`), dyld initializers each run via manual save/`run_interp`/restore (`:2719–2725`, **not** via `run_guest_fn2`), main `run_interp` (`:2726`), then `drain_atexit_filtered(0); drain_tlv_dtors();` (`:2727`) | `run_mode :2652–2729` |
| TLV dtors: `_Thread_local` LIFO list filled by the `__tlv_atexit/__cxa_thread_atexit` intercept; drained in full by `drain_tlv_dtors()` | `:1006–1012`, `:942–947` |
| `in_regions(a,sz)` region test; `strip_pac(a)`; `import_name_for_pc(pc)` returns NULL for guest Pcs; `wr_mem(addr,v,size)` is the guest-write helper (fault-recovering) | `:111`, `:288`, `:252–259`, `:134` |
| `tl_host_call(fn,a0,…,a5,stack_args,n_stack)` host gate | `:39–40` decl |
| No `pthread_key_*` intercept exists; `README.md:78` still lists "TLS destructor callbacks" under *Not yet* | grep: zero hits in `src/tl.c` |

## 3. Data structures

```c
/* beside ThreadCtx (tl.c:687) — see §9 step ordering for the forward-declare */
#define TL_PTHREAD_KEYS_MAX   512   /* Darwin PTHREAD_KEYS_MAX */
#define TL_PTD_ITERATIONS       4   /* Darwin PTHREAD_DESTRUCTOR_ITERATIONS */

typedef struct {
    uint64_t dtor;      /* guest VA, PAC-stripped at create; 0 = NULL */
    uint32_t gen;       /* bumped by every delete; invalidates stale cells (§3.1) */
    int      in_use;    /* guarded by g_tl_keys_lock */
} TlKey;
static TlKey g_tl_keys[TL_PTHREAD_KEYS_MAX];            /* static, zero-init */
static pthread_mutex_t g_tl_keys_lock = PTHREAD_MUTEX_INITIALIZER;

typedef struct {
    uint64_t v;
    uint32_t gen;
} TlKeyVal;             /* 16 B/cell (with padding) */

struct ThreadCtx {      /* existing fields unchanged, plus: */
    /* …host, guest_start, arg, retval, detached, next… */
    TlKeyVal key_vals[TL_PTHREAD_KEYS_MAX];  /* embedded, see below */
    int      key_state; /* 0 live · 1 draining · 2 drained */
};
static ThreadCtx g_main_ctx;                  /* static; never freed/detached */
```

Decisions (each deliberate, diffable):

- **Embedded `key_vals[512]` in `ThreadCtx`, not a side pointer.** Node/12
  sketched a `calloc`'d pointer; embedding is better here: `ThreadCtx` is
  already `calloc`'d at `pthread_create` (`:1099`), so cells start zeroed with
  **no new allocation, no `ENOMEM` path, and no new free site** — the existing
  `free(found)` in `pthread_join` (`:1119`) and `free(ctx)` in the detached
  epilogue (`:2311`) each release the values with the ctx. Cost is ~8 KiB per
  guest thread, once. `g_main_ctx` static costs the same in BSS.
- **Placement:** put the `TlKey` table + lock + `g_main_ctx` next to the
  `run_guest_handler` block (`:868–894`) so the drain can call it without new
  forward declarations, exactly where node/12 (§9.1) suggested. `ThreadCtx`
  must be declared before `tl_self_ctx` (`:263` area) is added — move the
  typedef above `:263` or forward-declare `typedef struct ThreadCtx ThreadCtx;`
  there and keep the definition at `:687`. Either is fine; do not duplicate
  the definition.
- **Values are opaque 64-bit words** (guest VA or scalar). `tl` never
  dereferences a value except handing it to a destructor as `x0` (§7).

### 3.1 Generation invariant (delete/recreate safety)

A slot's `gen` starts at `0` (first incarnation), is **bumped by every
`pthread_key_delete`** and never reset. A never-set cell is `{v=0, gen=0}`.
Reads/drains accept a cell only if `slot.in_use && cell.gen == slot.gen`
(and, for the drain, `cell.v != 0`). This is safe at `gen==0` because a
never-set cell has `v==0`, indistinguishable from "set to NULL" — POSIX
suppresses the destructor for NULL values either way. After delete+recreate
(same slot, new `gen`), every stale cell in every live thread — including
`g_main_ctx`'s — mismatches and reads as never-set, with no walk of
`g_threads` at delete time. **Do not "optimise" by dropping the gen compare.**
`gen` wraparound after 2³² delete/recreate cycles of one slot is accepted
(same bound class as host implementations).

## 4. Current-context resolution and nesting depth

Add beside `cpu` (`:263`):

```c
static _Thread_local ThreadCtx *tl_self_ctx;   /* this host thread's guest ctx */
static _Thread_local int tl_nested_depth;      /* run_guest_fn2 nesting */

static ThreadCtx *tl_cur_ctx(void){
    if (tl_self_ctx) return tl_self_ctx;
    /* Fallback only: a host thread running guest code without an established
     * ctx (future IMP/GCD entry paths). Scan by host identity. */
    pthread_t self = pthread_self();
    pthread_mutex_lock(&g_threads_lock);
    ThreadCtx *found = NULL;
    for (ThreadCtx *c = g_threads; c; c = c->next)
        if (c->host == self) { found = c; break; }
    pthread_mutex_unlock(&g_threads_lock);
    return found;
}
```

Rules:

- **Set it, never scan on the hot path:** `tl_self_ctx = ctx` first thing in
  `guest_thread_entry` (from the `arg` pointer, before `memset(&cpu)` at
  `:2297` — this also closes the `ctx->host` publication race at `:1104` for
  all key operations), cleared to `NULL` **after** the drain in the epilogue.
  For main: `tl_self_ctx = &g_main_ctx` in `run_mode` before the initializer
  loop (`:2719`) — see §6.3.
- **Do not swap `tl_self_ctx` inside `run_guest_fn2`.** A destructor runs *on
  the dying thread* with `cpu` zeroed and re-pointed at the handler stack;
  leaving `tl_self_ctx` alone is exactly what makes its
  `setspecific/getspecific` hit the right `key_vals`. A future entry helper
  that establishes guest execution on a foreign host thread owns
  setting/restoring `tl_self_ctx` paired with its own `cpu` handling.
- **`tl_nested_depth`**: increment around the `run_interp()` call in
  `run_guest_fn2` (`:889`), and around each initializer `run_interp()` in
  `run_mode` (`:2722`) — initializers are guest execution from the host's
  point of view even though they don't go through `run_guest_fn2`. Main's own
  `run_interp` (`:2726`) and `guest_thread_entry`'s (`:2302`) stay depth 0;
  that distinction is what §5's `pthread_exit` rules consume. (`tl_once_depth`
  at `:915` is a separate, pre-existing counter for `pthread_once` only —
  do not conflate or merge.)

## 5. The four intercepts + the `pthread_exit` rewrite

All five live in `host_call_dispatch`, immediately after the existing
`pthread_exit` line (`:1135`), before the generic fallthrough. Guest args are
`cpu.x[0]`, `cpu.x[1]`; the return convention is the neighbours':
`cpu.x[0] = result; cpu.pc = strip_pac(cpu.x[30]); return;`
(`EINVAL`/`EAGAIN` are the host `<errno.h>` values — same Darwin numbering
the guest expects). **No guest key or destructor is ever passed to a host
`pthread_key_*` function.**

| Entry | Behaviour | Errors |
|---|---|---|
| `pthread_key_create(key_out, dtor)` | Under `g_tl_keys_lock`: first-fit **ascending** free slot; store `strip_pac(cpu.x[1])` as `dtor` (accept any word — classification is at drain time, §7); `wr_mem(key_out, slot, 8)` (Darwin `pthread_key_t` is `unsigned long`). First-fit makes delete→recreate return the same number; §3.1 makes the reuse safe. | `key_out==0` → `EINVAL`. No free slot (all 512 live) → `EAGAIN`. |
| `pthread_key_delete(key)` | Under lock: validate, mark `in_use=0`, `dtor=0`, `gen++`. Runs **no** destructor and clears **no** per-thread cell (§3.1 handles staleness). | `key ≥ 512` or slot not in use → `EINVAL`. No ctx needed. |
| `pthread_setspecific(key, value)` | `ctx = tl_cur_ctx()`; snapshot `(in_use, gen)` under lock; if live, write `ctx->key_vals[key] = {cpu.x[1], gen}` (lock-free — owner-thread invariant, §8). Value `0` suppresses that slot's destructor. | Bad/dead key, slot `≥512`, or `ctx==NULL` → `EINVAL`, with a `g_trace_imports` diagnostic on the NULL-ctx case (loud, never an orphan value). |
| `pthread_getspecific(key)` | Return `ctx->key_vals[key].v` iff slot live and generations match, else `0`. Invalid key / NULL ctx → `0` (no error channel exists; never crash). | — |

Key validation is on the **full 64-bit guest word**: `key > 511` is invalid —
do not truncate to 32 bits (a guest passing a stale host-pool key number from
a previous build must get `EINVAL`, not alias slot `n & 511`).

### 5.1 `pthread_exit` rewrite (replaces `:1135` wholesale)

```c
if (!strcmp(name,"pthread_exit")) {
    uint64_t v = cpu.x[0];
    ThreadCtx *c = tl_cur_ctx();
    if (tl_nested_depth == 0 && c && c != &g_main_ctx) {
        c->retval = v; cpu.x[0] = v; cpu.pc = 0; return;
        /* run_interp breaks (pc==0, :1227); guest_thread_entry captures,
         * drains keys, releases stack/ctx, and returns v to host join. */
    }
    if (c == &g_main_ctx && tl_nested_depth == 0) {
        tl_drain_thread_cleanup(&g_main_ctx);   /* §6.1; no epilogue on main */
        pthread_exit((void *)(uintptr_t)v);     /* accept host main semantics */
    }
    cpu.pc = 0; return;  /* nested: exit only the innermost guest fn */
}
```

Per case: **secondary depth-0** — `pc=0` converges normal-return and
`pthread_exit` onto the single epilogue (§6.2), so the guest stack `munmap`,
detached-ctx free, and key drain all run (today none do). **Nested
(depth > 0)** — a comparator, atexit handler, IMP, initializer, or *another
key destructor* calling `pthread_exit` ends only the innermost
`run_interp`; `run_guest_fn2` restores the outer `Cpu` (`:891`) and the host
caller resumes. It must **not** write `c->retval` in this branch. **Main
depth-0** — drain, then delegate to host `pthread_exit` (documented
divergence: there is no main epilogue to unwind to; the test in §10.7(c)
pins current host behaviour rather than asserting POSIX purity).

## 6. Where destructors run

### 6.1 The drain helper and overall ordering

```c
static void tl_drain_thread_keys(ThreadCtx *ctx){
    if (!ctx || ctx->key_state != 0) return;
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
            if (ctx->key_vals[k].gen != gen) continue;  /* stale or never set */
            uint64_t val = ctx->key_vals[k].v;
            if (!val) continue;
            ctx->key_vals[k].v = 0;    /* clear BEFORE the call (POSIX): a   */
            any = 1;                   /* reset during the call is re-served */
            tl_call_destructor(dtor, val);   /* §7; may re-enter freely      */
        }
        if (!any) break;
    }
    ctx->key_state = 2;
    /* Values still set after 4 passes are abandoned, as hosts do. If any
     * remain, log under g_trace_imports instead of failing the exit. */
}

static void tl_drain_thread_cleanup(ThreadCtx *ctx){
    drain_tlv_dtors();              /* C++ thread_local dtors first (glibc order) */
    tl_drain_thread_keys(ctx);
    drain_tlv_dtors();              /* key dtors may have registered thread_locals */
}
```

Ordering rationale, pinned because tests assert it: at secondary/main-return
exit the sequence is **atexit (main only, pre-existing) → TLV dtors → key
dtors → TLV dtors again**. TLV-first preserves today's `:2304`/`:2727`
behaviour for TLV-only guests byte-for-byte; the trailing second TLV drain
covers a key destructor that registers a `thread_local` (its dtor would
otherwise be stranded). The residual case — that second TLV drain's dtor
calling `setspecific` — is stranded keys, accepted and documented (POSIX
leaves cross-mechanism ordering unspecified; do not build an unbounded
alternating loop to chase it). Ascending key order within a pass is
deterministic for tests; POSIX leaves destructor order unspecified.

Re-entrancy semantics that fall out of clear-before-call + snapshot-per-slot:
a dtor resetting its **own** key is re-served next pass; setting a **higher**
key serves it later this pass; a **lower** key waits a pass; an always-reset
dtor runs **exactly 4** times and the thread still exits. `g_tl_keys_lock` is
held only for the two-word snapshot — a dtor calling
`pthread_key_create` mid-drain takes a fresh slot later passes may visit.
`key_state` + the clear rule make recursive/self drains (e.g. nested
`pthread_exit`, §5.1) safe: a second `tl_drain_thread_keys` call while
`key_state==1` is a no-op. `TL_MAX_STEPS` resets per `run_interp`
invocation (`:1223`), so each destructor gets a fresh budget, as today for
atexit handlers — a hanging dtor hangs natively, by design.

### 6.2 Secondary threads: drain in the `guest_thread_entry` epilogue

Reorder `:2302–2311` to:

```c
(void)run_interp();
ctx->retval = cpu.x[0];            /* capture FIRST — drain swaps cpu (§6.4) */
tl_drain_thread_cleanup(ctx);      /* NEW: guest stack + ctx still alive     */
tl_self_ctx = NULL;
/* existing: detached bookkeeping under g_threads_lock (:2305–2308),
 * munmap(stk) (:2309), free(ctx) if detached (:2311), return retval.       */
```

(replacing the bare `drain_tlv_dtors()` at `:2304` with the cleanup helper).
Consequences, all free: **join ordering** — the host thread does not return
until after the drain, so guest `pthread_join` (`:1108`) cannot observe
completion before dtors ran; **detached threads** drain on their own thread
before `free(ctx)` (embedded `key_vals` freed with it, §3); **guest stack**
stays mapped through the drain (dtors actually run on the handler stack,
§6.4, but stack-derived pointers a dtor touches still resolve).

### 6.3 Main thread: a ctx, and two drain points

- In `run_mode`, set `tl_self_ctx = &g_main_ctx` (and
  `&g_main_ctx` needs no init — static zero) after the guest stack is built
  and **before the initializer loop** (`:2719`; i.e. next to `memset(&cpu)`
  at `:2695`). Initializers may create keys — a NULL-ctx `setspecific` there
  must be impossible. `info`/`imports` modes return in `main()` (`:2746–2754`)
  before any guest code runs and never touch it.
- **Return-from-main** (`:2726–2727`): extend to
  `drain_atexit_filtered(0); tl_drain_thread_cleanup(&g_main_ctx);`
  (replacing the bare `drain_tlv_dtors()`, preserving atexit→TLV→keys order
  per §6.1). Putting keys after atexit also puts a dtor's `printf` ahead of
  the process's final stdio flush — same placement as glibc's
  `__call_tls_dtors` in `__run_exit_handlers`.
- **`exit()` intercept** (`:1086`): insert
  `tl_drain_thread_keys(tl_cur_ctx());` after `drain_atexit_filtered(0)` and
  before `fflush(NULL); _exit(code);`. This drains the *calling* thread's
  keys (main normally; a secondary thread calling `exit()` drains its own,
  then the process dies as today — other threads' keys are abandoned with
  the process, as on a host). Deliberately keys-only here (no
  `tl_drain_thread_cleanup`): `exit()` not draining TLV dtors is a
  **pre-existing** inconsistency with the return-from-main path (`:2727`
  does drain them) — flag it as a follow-up with its own test, don't fold it
  into this patch silently.
- **`_exit/_Exit`** (`:1092`): unchanged — neither atexit handlers nor key
  dtors run (§10.7 pins this).

### 6.4 Interaction with `_Thread_local cpu` and the nested interpreter

- `run_guest_fn2` saves/restores the whole `Cpu` (`:885`, `:891`), so calling
  it from the drain (deep inside `guest_thread_entry`, or inside the `exit()`
  intercept mid-guest-frame) leaves the caller's `cpu` intact. The one place
  this bites is §6.2: `ctx->retval` **must** be captured before the drain,
  because after it `cpu.x[0]` holds whatever the last save/restore left.
  (Existing code already captures at `:2303`; the drain goes strictly after.)
- Destructors run on the **handler stack** (`:872`), not the dying guest
  stack — consistent with atexit/`pthread_once` today; a dtor using
  `alloca`/VLAs or inspecting its frame sees that stack (accepted divergence,
  bonus: the drain survives a corrupt/overflowed guest stack).
- Faults during a destructor land on the innermost `_Thread_local`
  `g_fault_jb` (`:52`) exactly as atexit drains do today — pre-existing
  nested-interpreter behaviour, neither worsened nor fixed here; §10
  requires the crashing-dtor test so it stays loud (guest PC labelled,
  exit 139) rather than a bare host crash.

## 7. Calling the destructor: guest code, host import, or unknown

```c
static void tl_call_destructor(uint64_t dtor, uint64_t val){
    dtor = strip_pac(dtor);
    if (!dtor) return;
    if (in_regions(dtor, 1)) { run_guest_handler(dtor, val); return; }
    const char *nm = import_name_for_pc(dtor);              /* :252 */
    if (nm) {
        /* Canonical registered fn, NOT the raw word: shared-cache host fns
         * may legitimately sit at odd addresses (see the tagged-call
         * handling at :1231–1241, which re-derives fn by name the same way). */
        void *fn = NULL;
        pthread_mutex_lock(&g_imports_lock);
        for (int i = 0; i < g_nimports; i++)
            if (!strcmp(g_imports[i].name, nm)) { fn = g_imports[i].fn; break; }
        pthread_mutex_unlock(&g_imports_lock);
        if (fn) { (void)tl_host_call(fn, (long)val, 0,0,0,0,0, NULL, 0); return; }
    }
    fprintf(stderr, "tl-run: pthread key destructor %#llx is neither guest code "
                    "nor a known host import; skipping (value %#llx)\n",
            (unsigned long long)dtor, (unsigned long long)val);
}
```

`pthread_key_create(&k, free)` works through the host branch because guest
heap pointers are identity-mapped host `malloc` pointers today — the same
assumption the whole host-call layer rests on. The unknown class (garbage
word; future IMP/block trampolines owned by other agents) is **loudly
skipped, never called** — calling an unclassified word natively is the
original crash. This function is the single classification hook other agents
extend (register a trampoline classifier) instead of forking the drain.
`pthread_key_create` accepts any dtor word at registration (POSIX constrains
only the out-pointer); classification happens here, at drain time.

## 8. Concurrency invariants and rejected alternatives

- **Owner-thread invariant:** `key_vals` is touched only by the owning host
  thread (`setspecific`/`getspecific`/drain all run on the guest thread's own
  1:1 host thread, `:1103`). No lock on the cells. Document this at the
  `ThreadCtx` definition; a future pooled-host-thread design must revisit it.
- **Lock order:** `g_threads_lock` > `g_tl_keys_lock` > `g_imports_lock`,
  never inverted, and **no `tl` lock is ever held across a guest call, a host
  call, or `pthread_join`**: the drain holds `g_tl_keys_lock` only for the
  snapshot; `tl_cur_ctx`'s scan releases `g_threads_lock` before returning.
  A dtor calling `pthread_key_create/delete/setspecific`, `pthread_create`,
  or `pthread_join` therefore cannot deadlock on `tl` locks (node/42 WK6
  audit applies unchanged).
- **Race window, by design:** `setspecific` snapshots `(in_use, gen)` under
  lock, then writes the cell unlocked. A concurrent `key_delete` in between
  yields a cell with a stale `gen` — invisible to reads/drain, i.e.
  equivalent to set-then-delete. Using a key concurrently with its deletion
  is POSIX-undefined anyway; §3.1 makes it benign here.
- **Rejected: one host shim key** whose native x86 trampoline drains all
  guest keys at host thread exit — it would run the interpreter inside
  libpthread teardown (locks possibly held, `sigaction` reinstalls), order
  arbitrarily against other host dtors, and never fire for pooled host
  threads `tl` doesn't own the exit of. `tl` already owns both guest exit
  choke points (§6.2, §6.3); drain there, deterministically.
- **Rejected: route guest keys through host keys with NULL dtors + a shadow
  values array** — still leaks host key numbers into guest-visible results,
  shares the 512-exhaustion pool with host code for no gain, and needs the
  same shadow array anyway.
- **Rejected: clear all threads' cells at `key_delete`** — O(threads) under a
  lock, races detached-ctx freeing, special-cases main. Generations are O(1)
  and cover main for free (§3.1).

## 9. Implementation checklist (in order; all in `src/tl.c` unless noted)

1. **Declarations:** forward-declare `ThreadCtx` (or move its typedef) above
   `cpu` (`:263`); add `tl_self_ctx` + `tl_nested_depth` + `tl_cur_ctx()`
   (§4). Add `key_vals[512]` + `key_state` to `ThreadCtx` (`:687`).
2. **Table:** add `TlKey`/`g_tl_keys`/`g_tl_keys_lock`/`g_main_ctx` beside the
   atexit block (`:868`); add `tl_call_destructor` (§7),
   `tl_drain_thread_keys` + `tl_drain_thread_cleanup` (§6.1).
3. **Nesting:** `tl_nested_depth++/--` around `run_interp()` in
   `run_guest_fn2` (`:889`) and around each initializer `run_interp()` in
   `run_mode` (`:2722`).
4. **Intercepts:** the four `pthread_key_*` arms and the `pthread_exit`
   rewrite (§5, §5.1) immediately after `:1135`, before the generic
   fallthrough.
5. **Secondary epilogue:** `tl_self_ctx = ctx` at `guest_thread_entry` entry;
   reorder the epilogue per §6.2 (capture → cleanup → `tl_self_ctx=NULL`).
6. **Main:** `tl_self_ctx = &g_main_ctx` before the initializer loop
   (`:2695` area); extend `:2727` (return-from-main) and `:1086` (`exit()`)
   per §6.3. Leave `_exit/_Exit` (`:1092`) untouched.
7. **Tests** per §10; `README.md:78` — drop "TLS destructor callbacks" from
   *Not yet* only when §10 items 1–9 pass (the TLV half already landed;
   this patch is the remaining half).

## 10. Test plan

New guest `tests-src/pthread_keys_test.c` (auto-globbed by the `guest-tests`
loop, `Makefile:22`), plus one line in `make test` after `thread_test`
(`Makefile:36`): `./tl-run testdata/pthread_keys_test.arm64`.
Each sub-test prints a tagged line with exact values; assert ordering and
counts, not merely "no crash" — the historical failure is a crash *after*
the last print. Run everything under `make test` plus a
`TL_TRACE_IMPORTS=1` pass for item 12.

1. **Basic + isolation + join ordering:** main and one worker set distinct
   values under distinct keys; worker's dtor prints its value **before**
   main's `pthread_join` returns (§6.2); each thread's `getspecific` is NULL
   for the other's key; main's dtor runs at return-from-main (§6.3).
2. **`pthread_exit` path:** worker sets a value, `pthread_exit((void*)7)` →
   dtor runs, `pthread_join` yields `7`, clean exit (exercises §5.1 + §6.2;
   catches the old bypass).
3. **Reset-in-destructor:** dtor re-sets its key once (served pass 2), then
   clears; variant that always re-sets runs **exactly 4** times
   (`PTHREAD_DESTRUCTOR_ITERATIONS`), thread still exits. Guest-memory
   counter asserted.
4. **Suppression:** `setspecific(k, NULL)` before exit → no call. Key created
   with NULL dtor → no call, no crash.
5. **Delete/recreate:** delete a key whose value is set in a still-live
   second thread → no dtor at that thread's exit; recreate (first-fit reuses
   the slot) → that thread's `getspecific` is NULL until set (§3.1).
6. **Host-import + unknown dtors:** `pthread_key_create(&k, free)` with a
   guest-`malloc`'d pointer → no crash, subsequent `malloc` coherent (§7).
   Separately, an unknown dtor word → diagnostic on stderr, exit 0.
7. **Main-thread exits:** main's value appears in the dtor on (a) return from
   `main`, (b) `exit(3)` — with `atexit` handlers ordered before it (§6.3) —
   and (c) is **absent** under `_exit(3)`. Sub-case: main-thread
   `pthread_exit(0)` drains then host-exits (pins §5.1 main branch).
8. **Stress/exhaustion:** 8 threads × distinct keys/values, all joined →
   each dtor exactly once with its own value (atomic guest counter == 8,
   values as a sorted set). 512 keys created OK; 513th → `EAGAIN`; delete
   one → create succeeds; `key_delete` of a dead/out-of-range key →
   `EINVAL`; `setspecific` on a dead key → `EINVAL`.
9. **Nested use:** a dtor that calls `pthread_getspecific` (sees its own
   cleared slot → NULL), `pthread_create`+`join` of a short worker, and
   `pthread_exit` — all complete, no deadlock, no double-drain (§5.1
   nested branch, §6.1 `key_state`).
10. **Crashing destructor:** NULL-deref in a dtor → loud diagnostic naming
    the guest PC, exit 139; not a bare host crash, not a hang (§6.4).
11. **Regressions:** full `make test` (atexit / `pthread_once` /
    qsort-comparator / TLV paths share `run_guest_fn2` and now
    `tl_nested_depth`); a C++ guest `thread_local` still destructs via the
    TLV path, ordered before key dtors (§6.1); `thread_test` unchanged.
12. **Forbidden-call audit:** `TL_TRACE_IMPORTS=1` run shows the four
    `pthread_key_*` names intercepted (never reaching the generic host-call
    log line), and `grep pthread_key src/tl.c` shows **no host
    `pthread_key_*` call site** for guest keys — only `tl`'s own table
    functions and the intercept `strcmp`s.

### Acceptance

§9 complete; §10.1–§10.9 pass with exact-output assertions under `make test`
(×3 identical, per house bisect norms); §10.10 loud failure; §10.12 audit
clean; no new `src/` files; `README.md:78` amended per §9.7.
