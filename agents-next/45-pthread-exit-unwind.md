# 45 — Guest `pthread_exit` as unwind to the `pc == 0` sentinel: never host-`pthread_exit` mid-dispatch

| | |
|---|---|
| Agent | 45/50 — `pthread_exit` unwind spec |
| Owns | Reimplementing the guest `pthread_exit(retval)` intercept as a synthetic return to the existing `pc == 0` sentinel, so the `guest_thread_entry` epilogue runs (retval capture, TLS destructor drains, detached bookkeeping, stack `munmap`, ctx `free`) instead of host-`pthread_exit()` killing the host thread from inside `host_call_dispatch`. |
| Inputs | `agents-node/12-pthread-keys.md` §1.3, §5.1–§5.5 (the exit points this change must converge on; its §5.2 sketch is the starting point, refined here), `agents-node/11-tls.md` teardown order, `agents-next/42-worker-threads.md` §5.2/§5.3 (shared `tl_self_ctx` prerequisite), `src/tl.c` (cite by name; line numbers at writing: intercept `host_call_dispatch` ~1135, `run_interp` break ~1227, `guest_thread_entry` ~2290) |
| Output | This design. No code in this document's diff. §7 is the work list; §6 is the acceptance test list. |

**Verdict up front:**

- Today the intercept is one line — `pthread_exit((void *)(uintptr_t)cpu.x[0])`
  at `host_call_dispatch` — which exits the **host** thread mid-dispatch and
  skips every line of the TL epilogue. The join value accidentally survives
  (host `pthread_join` receives it), which is why the bug hides; everything
  else the epilogue owns is leaked or never run (§1).
- Fix: three cases, one mechanism (§2–§3). At depth 0 on a secondary guest
  thread, store the value and set `cpu.pc = 0`; `run_interp()`'s top-of-loop
  break then unwinds exactly like a normal return-to-sentinel, and the one
  epilogue in `guest_thread_entry` captures the value, drains TLS
  destructors (TLV today, `pthread_key` destructors once
  `agents-node/12` lands), unmaps the guest stack, and returns the value for
  host join — join ordering falls out with no new synchronisation.
- Nested calls (depth > 0: comparators, `pthread_once` bodies, atexit/TLV
  handlers, destructors, `objc_msgSend` IMPs) take the same `pc = 0`, which
  exits only the innermost `run_interp()` inside `run_guest_fn2`; the host
  caller resumes its outer guest frame. The thread does **not** die — a
  documented, loudly traced divergence (§4), strictly better than host death
  corrupting the libSystem host frame that invoked the callback.
- The main thread has no epilogue to unwind to: drain its TLS destructors,
  then delegate to host `pthread_exit` and accept host semantics
  (`agents-node/12` §5.2's main case, kept verbatim).
- Prerequisites, shared with `agents-node/12` §5.4 and `agents-next/42`
  WK2 — land **once**, not per agent: `_Thread_local ThreadCtx *tl_self_ctx`,
  `_Thread_local int tl_nested_depth`, `static ThreadCtx g_main_ctx`, and a
  `tl_cur_ctx()` resolver. This change can land before 12 (the TLV-drain and
  epilogue-leak fixes are worthwhile immediately); 12 then adds one call
  inside the drain helper defined here (§5, §7).

---

## 1. Today: what the one-liner skips

`host_call_dispatch` intercept (current code):

```c
if (!strcmp(name, "pthread_exit")) { pthread_exit((void *)(uintptr_t)cpu.x[0]); }
```

It is called from `run_interp()` (the `import_name_for_pc` → `host_call_dispatch`
→ `continue` path), so host `pthread_exit` tears the thread down from inside
two TL frames plus whatever host frames sit above them. Skipped, forever:

1. **`drain_tlv_dtors()` never runs.** Registered via the
   `__tlv_atexit`/`__cxa_thread_atexit` intercepts (`tls_tlv_dtors`, drained
   only in `guest_thread_entry` after `run_interp` returns, and on
   return-from-main). A guest thread that exits via `pthread_exit` — the
   normal exit path for, e.g., libuv threadpool workers and Node Workers
   (`agents-next/42` §2) — silently loses every C++ `thread_local` destructor.
2. **Guest-stack mapping + region leak.** The 8 MiB + guard-page `mmap` and
   its `add_region` entry are never `munmap`'d (epilogue `munmap` at
   `guest_thread_entry`), pinning 8 MiB per `pthread_exit` thread and growing
   the region registry (`MAX_REGIONS` failures under churn, `agents-next/42`
   W5). Note the epilogue itself never calls `remove_region_range` today —
   a pre-existing stale-region bug for *normal-return* threads that becomes
   load-bearing once every thread exits through this epilogue (§5).
3. **Detached-ctx leak.** A detached thread's `ThreadCtx` is removed from
   `g_threads` and freed only in the epilogue; via host `pthread_exit` it
   accumulates in the list forever. (Joinable ctxs escape only because
   `pthread_join`'s intercept frees the ctx it finds — the stack mapping in
   item 2 still leaks.)
4. **Nested contexts are corrupted, not just skipped.** `pthread_exit` from
   inside a `qsort` comparator (`guest_qsort_thunk` → `run_guest_fn2`), a
   `pthread_once` init routine (dispatch holds `g_pthread_once_lock` across
   the handler, `tl_once_depth` notwithstanding), an `atexit`/TLV drain, or a
   future IMP/GCD block kills the host thread inside a libSystem host frame;
   `run_guest_fn2`'s saved-`Cpu` restore never runs, locks stay held, and the
   outer guest frame dies with it. POSIX-undefined in several of these cases,
   but the failure mode is a wedged or half-dead process, not a clean thread
   exit.
5. **Host TLS destructors run in the wrong context.** Host libpthread
   teardown for the host thread's own keys fires from inside dispatch —
   before any guest destructor (which never run, item 1) — potentially with
   TL locks held by the interrupted frames. With the unwind, host teardown
   still runs, but only after `guest_thread_entry` returns, i.e. after guest
   drains, in plain libpthread context. That ordering inversion is a
   side-effect benefit of the fix, not a goal.

## 2. The mechanism: `pc == 0` already is the thread-exit sentinel

No new unwind machinery is needed; three existing facts compose:

- `guest_thread_entry` starts the guest thread with `cpu.x[30] = 0`, so a
  normal `RET` lands on `pc == 0`; `run_interp()` breaks at the top of its
  loop (`if (cpu.pc == 0) break;`) **before** fetching or region-checking.
- `run_guest_fn2` (the single choke point for *every* nested guest entry:
  comparators, `bsearch`, `pthread_once`, atexit/TLV drains, TLV init funcs)
  saves the whole `_Thread_local Cpu` by `memcpy`, zeroes it, sets
  `x[30] = 0`, re-enters `run_interp()`, and restores the saved `Cpu` —
  so `pc = 0` from a nested guest frame exits only that invocation.
- `host_call_dispatch` returns to `run_interp`'s `continue`, which re-enters
  the top-of-loop break within one iteration. Setting `cpu.pc = 0` in the
  intercept therefore *is* a return, with no `longjmp`, no new jump buffer
  (the fault `sigsetjmp` at `g_fault_jb` stays exclusively for memory faults),
  and no guest frames executed on the way out: guest stack-object
  destructors/EH cleanups do not run, exactly as with a normal `RET` to the
  sentinel today (§8).

`pthread_exit(v)` is thus, mechanically, "set `x0 = v`, return to the
sentinel," with the case split deciding *which* `run_interp` invocation's
sentinel — the thread's (depth 0) or the innermost handler's (depth > 0).

## 3. The intercept rewrite

```c
if (!strcmp(name, "pthread_exit")) {
    uint64_t v = cpu.x[0];
    ThreadCtx *c = tl_cur_ctx();
    if (tl_nested_depth == 0 && c && c != &g_main_ctx) {
        c->retval = v; cpu.x[0] = v; cpu.pc = 0; return;
        /* run_interp top-of-loop breaks; guest_thread_entry captures
         * (idempotent), drains, unmaps, returns v to host join. */
    }
    if (tl_nested_depth == 0 && c == &g_main_ctx) {
        tl_drain_thread_exit(c);                 /* §5; no epilogue on main */
        if (g_trace_imports)
            fprintf(stderr, "tl-run: pthread_exit on main thread -> drain + host pthread_exit (host semantics)\n");
        pthread_exit((void *)(uintptr_t)v);      /* the ONLY guest-triggered
                                                    host pthread_exit left */
    }
    /* Nested (depth > 0) or no-epilogue context: unwind only the innermost
     * guest fn. The thread does NOT die; say so loudly. */
    if (g_trace_imports)
        fprintf(stderr, "tl-run: pthread_exit(%#llx) at nested depth %d unwinds innermost guest fn only\n",
                (unsigned long long)v, tl_nested_depth);
    cpu.pc = 0; return;
}
```

Rules embedded in the sketch, each load-bearing:

- **Depth-0 secondary: no drain in dispatch.** Draining here would run
  destructors mid-dispatch, inside the dying `run_interp`, before the
  epilogue's capture-first ordering (§5) could protect `retval`, and would
  duplicate the epilogue's bookkeeping (or worse, skip it once). The
  epilogue is the single drain point — that convergence is the whole design
  (`agents-node/12` §5.1).
- **Store `c->retval = v` *and* leave `cpu.x[0] = v`.** The store makes the
  value survive any later `Cpu` save/restore confusion; the epilogue
  re-capture from `cpu.x[0]` is then idempotent. Never derive the retval
  from `run_interp()`'s return value (`(int)(cpu.x[0] & 0xFF)` truncates to
  a byte; it is discarded in `guest_thread_entry` today and stays discarded).
- **Never `cpu.pc = strip_pac(cpu.x[30])`.** `pthread_exit` does not return
  to the guest caller at any depth; the nested case returns to the *host*
  caller of `run_guest_fn2`, which restores the outer `Cpu` itself.
- **Nested `x0` is left as `v`.** `run_guest_fn2` returns `cpu.x[0]` as the
  guest fn's return value, so a comparator that called `pthread_exit(0)`
  appears to return 0 to `qsort`/`bsearch`. Documented artifact (§4, §6.5);
  overwriting it would be a lie of a different shape with no principled
  value to write.
- **No guest `errno` write, no error return.** POSIX `pthread_exit` has
  neither; at depth 0 nobody resumes to observe `errno`, and the nested
  caller that *does* resume must see its errno untouched.
- **Nested branch must not touch `c->retval`.** A destructor that calls
  `pthread_exit(w)` during the drain (§4) must not clobber the depth-0
  value already captured; the epilogue takes `rv` from `ctx->retval`, not
  from post-drain `cpu.x[0]`.

### 3.1 Prerequisites: `tl_self_ctx`, `tl_nested_depth`, `tl_cur_ctx()`

```c
static _Thread_local ThreadCtx *tl_self_ctx;   /* beside _Thread_local Cpu cpu */
static _Thread_local int tl_nested_depth;      /* 0 in guest_thread_entry/main interp */
static ThreadCtx *tl_cur_ctx(void){
    if (tl_self_ctx) return tl_self_ctx;
    pthread_t me = pthread_self();             /* fallback scan only */
    pthread_mutex_lock(&g_threads_lock);
    ThreadCtx *r = NULL;
    for (ThreadCtx *c = g_threads; c; c = c->next) if (c->host == me) { r = c; break; }
    pthread_mutex_unlock(&g_threads_lock);
    return r;
}
```

(`ThreadCtx` is typedef'd *after* `cpu` today; forward-declare it or move the
typedef up — `agents-node/12` §9 item 1, same edit. One definition shared
with 12/42-WK2; this doc does not get its own copy.)

- **Set/clear points.** `guest_thread_entry`: `tl_self_ctx = ctx` from the
  `arg` pointer, before `memset(&cpu, …)` and `run_interp`; cleared to `NULL`
  *after* the drain (destructors' `setspecific`/`getspecific`/`pthread_exit`
  classification must still resolve the dying thread). Main: `tl_self_ctx =
  &g_main_ctx` in `run_mode` after the `memset(&cpu, …)` setup, before the
  initializer loop, so initializers can never observe a NULL ctx
  (`agents-node/12` §5.3). `g_main_ctx` is never linked into `g_threads`,
  never detached, never freed.
- **Why not scan `g_threads` by `pthread_self()` as the primary lookup:**
  `ctx->host` is stored by the creator *after* host `pthread_create` returns,
  so a thread that calls `pthread_exit` in its first instructions races the
  store. `tl_self_ctx` from `arg` has no window. The scan fallback exists
  only for a future foreign host thread running guest code without an
  established ctx — and a NULL result is itself a case (§4, last row), never
  an excuse to host-exit.
- **`run_guest_fn2` swaps `cpu` but never `tl_self_ctx`.** A destructor runs
  *on the dying thread*; its key/TLS operations must hit the dying thread's
  state. Depth, by contrast, is bumped around its `run_interp()` call
  (`tl_nested_depth++` before, `--` after). The manual initializer loop in
  `run_mode` (saved-`Cpu` + `run_interp` per initializer) bumps depth the
  same way around each call — it is a nested guest entry in everything but
  the helper it uses. The two depth-0 interps (thread entry, main) never bump.

## 4. Case matrix

| Context at intercept | Depth | Behaviour | Why |
|---|---|---|---|
| Secondary thread, ordinary code (incl. deep guest call chains) | 0 | `pc = 0` → epilogue: capture, drain TLS, detached bookkeeping, `munmap`, `free` if detached, return `v` | Host thread does not return until after drains ⇒ `pthread_join` cannot observe completion before destructors run (POSIX ordering, free) |
| Secondary thread, inside `run_guest_fn2` (qsort/bsearch comparator, `pthread_once` body, atexit drain, TLV init func, IMP/block trampoline) | ≥1 | `pc = 0` exits that fn; host caller resumes outer guest frame; thread lives; trace line | There is no guest caller frame to unwind through — the caller is libSystem/host code whose stack must not be abandoned. Divergence from native (thread would die), loudly labelled |
| Inside a TLS/key destructor during the epilogue drain | ≥1 (drain calls `run_guest_handler`) | Same nested rule; drain loop continues with the next destructor; original `v` preserved in `ctx->retval` | `drain_tlv_dtors` pops before calling and keys clear-before-call (`agents-node/12` §5.5), so resumption is safe; `key_state` guard prevents re-entrant drain. Matches 12 §5.2's reading of an unspecified corner |
| Main thread, top-level interp | 0 | Drain main TLS via `tl_drain_thread_exit(&g_main_ctx)`, then host `pthread_exit(v)`; trace line. **No** `atexit` drain | No epilogue exists to unwind to; the host main thread cannot return. `pthread_exit` is not `exit()` — process atexit handlers do not run. Post-call lifetime is host-defined (12 §5.2 accepted divergence; pinned by test §6.8) |
| Main-thread initializer (`run_mode` loop) | ≥1 (bumped, §3.1) | That initializer abandoned; loop restores saved `Cpu`, proceeds to next initializer | Initializers are nested entries; killing the process from a library init's `pthread_exit` is strictly worse than the labelled divergence |
| Foreign host thread, no ctx (`tl_self_ctx == NULL`, scan miss) — future GCD/IMP pools | 0 but no epilogue on this stack | `pc = 0` + trace; execution returns to the foreign host caller | Depth 0 alone does not imply an epilogue exists; the predicate is `c && c != &g_main_ctx`, not depth alone. Host-exiting a pooled thread would corrupt its host caller's stack (cf. `agents-app/23` GCD stopgap note) |

Every row returns from dispatch; `pthread_exit` is unreachable on a second
call at depth 0 (the loop has broken) and idempotent at depth ≥ 1.

## 5. The epilogue: one drain helper, capture-first

`guest_thread_entry` becomes (changes bolded in prose; current order is
capture → `drain_tlv_dtors()` → registry/`munmap`/`free`):

```c
tl_self_ctx = ctx;
memset(&cpu, 0, sizeof(cpu));
/* ... sp/pc/x0/x30=0 as today ... */
(void)run_interp();
ctx->retval = cpu.x[0];            /* FIRST, full 64-bit; never run_interp rc */
tl_drain_thread_exit(ctx);         /* REPLACES bare drain_tlv_dtors() */
tl_self_ctx = NULL;
/* existing detached bookkeeping under g_threads_lock ... */
remove_region_range((uint64_t)(uintptr_t)stk,
                    (uint64_t)(uintptr_t)stk + stacksz + 0x1000);   /* NEW */
munmap(stk, stacksz + 0x1000);
void *rv = (void *)(uintptr_t)ctx->retval;
if (should_free) free(ctx);
return rv;
```

```c
static void tl_drain_thread_exit(ThreadCtx *ctx){
    /* TLV dtors today; key dtors added here by agents-node/12 (one call,
     * inside this helper). Outer loop covers cross-registration:
     * a key destructor may __cxa_thread_atexit, a TLV destructor may
     * setspecific — repeat until quiescent, bounded like the drains. */
    for (int pass = 0; pass < 4; pass++) {
        drain_tlv_dtors();
        /* tl_drain_thread_keys(ctx);            -- agents-node/12 §5.5 */
        if (tls_tlv_ndtors == 0) return;         /* (+ key quiescence test) */
    }
    if (g_trace_imports) fprintf(stderr,
        "tl-run: thread-exit TLS drain not quiescent after 4 passes (ctx=%p); abandoning remainder\n", (void *)ctx);
}
```

Ordering/identity requirements this locks in:

- **Capture before drain.** Each destructor runs via `run_guest_fn2`, which
  saves/restores `Cpu` today — so `cpu.x[0]` would survive — but the
  epilogue must not depend on that implementation detail, and `rv` is taken
  from `ctx->retval` regardless. (Same rule as `agents-node/12` §5.4.3.)
- **TLV before keys, looped.** `agents-node/11` teardown order (TLV LIFO,
  then keys); the outer repeat-until-quiet loop (≤4) covers the
  cross-registration edge both inner drains miss alone. Each inner drain
  keeps its own pop-before-call / clear-before-call / iteration-cap
  semantics; this helper adds no re-entrancy of its own beyond the loop,
  and 12's `key_state` guard makes stray recursive calls no-ops.
- **Guest stack and ctx stay alive through the drain** (`munmap`/`free`
  after). Destructors execute on the per-thread handler stack
  (`run_guest_fn2`), not the dying guest stack — consistent with atexit
  handlers today — but keeping the mapping costs nothing and matches host
  behaviour if a destructor touches a stack-derived pointer. Bonus: the
  drain still works if the guest stack was corrupted on the way out.
- **`remove_region_range` before `munmap` is part of this change**, not an
  optional cleanup: the current epilogue `add_region`s the stack and never
  removes it, so a reused VA would falsely validate. It becomes load-bearing
  the moment *every* thread exit (not just normal returns) flows here.
- **Main-thread reuse.** `tl_drain_thread_exit(&g_main_ctx)` is also the
  §3 main-`pthread_exit` drain. The other two main drain sites —
  return-from-main (`run_mode` post-`run_interp`, currently
  `drain_atexit_filtered(0)` then `drain_tlv_dtors()`) and the `exit`
  intercept — are owned by `agents-node/12` §5.3 (keys added after atexit);
  this doc touches neither. `exit()` from a secondary thread stays the
  current process-wide `_exit` path (the worker variant is `agents-next/42`
  WK3); `_exit`/`_Exit` stay drain-free, per POSIX.

## 6. Test plan (`make test` guests, `TL_TRACE_IMPORTS=1`)

Extend `tests-src/thread_test.c` (existing join-sum/counter harness) or add
a sibling `tests-src/*.c` (auto-built by the `guest-tests` loop; register
its run line in the `Makefile` `test` target beside `thread_test`). Assert
exact counters/values at every step — the historical failure mode here is
silent skipping, and "no crash" proves nothing. Tagged prints; join values
checked after each join returns.

1. **Basic value + ordering.** Worker TLS-registers a destructor, then
   `pthread_exit((void *)7)` from a helper ~16 frames deep. Destructor flag
   (guest global) set exactly once; `pthread_join` yields `7`; flag already
   set when join returns (drain-before-join-observable, §4 row 1). Parity:
   a second worker returning `(void *)7` normally produces identical
   flag/value — exits converge.
2. **TLV destructor parity.** `__cxa_thread_atexit`/`__tlv_atexit` dtor
   (declare directly if the guest clang RTL doesn't emit registration for a
   `thread_local`) runs exactly once on the `pthread_exit` worker *and* on
   the normal-return worker; never on the main thread at worker exit.
3. **Detached churn.** 200 sequential detached threads each
   `pthread_exit(NULL)` with a dtor incrementing a guest atomic; main
   waits on the counter. All 200 dtors run, process exits cleanly — catches
   the epilogue/stack/region leaks (§1 items 2–3) as hangs or cap failures.
4. **Pointer retval identity.** Worker `pthread_exit(p)` for a heap `p`;
   join's `*retval == p` bit-exact (full 64-bit, no `& 0xFF` truncation).
5. **Nested comparator.** `qsort` comparator calls `pthread_exit(0)` once
   (guest flag). Process survives, trace shows the nested-unwind line,
   a subsequent worker `pthread_exit(9)` still joins as `9` (depth restored).
   Do **not** assert sorted output — the §3 `x0` artifact makes the
   comparator's effective return `v`; assert survival + labelling only.
6. **Destructor calls `pthread_exit`.** Two TLV dtors (order LIFO known);
   the first-run dtor calls `pthread_exit((void *)99)`. Assert: second dtor
   still runs exactly once, join value is the thread's original `v`, not 99.
7. **`pthread_once` body calls `pthread_exit`.** Survival + trace line;
   pin whatever the once shadow state does today (marked done) so the
   divergence is deliberate, per §4.
8. **Main-thread `pthread_exit` (separate fixture/process).** Main registers
   a TLV dtor, flushes a marker, calls `pthread_exit((void *)3)`. Assert
   the marker **and** the dtor line reached stdout (drain-before-host-exit);
   record the observed process exit status on the target OS in the test
   comment — the assertions are the drain lines, not a guessed status.
9. **Crashing destructor during `pthread_exit` drain.** Null-deref dtor →
   loud diagnostic naming the guest PC, exit 139-class; not a bare host
   crash, not a hang (pre-existing `run_guest_fn2` fault behaviour, pinned).
10. **Forbidden-call audit.** `grep 'pthread_exit(' src/tl.c` shows exactly
    one guest-triggered host call site (the §3 main branch); a
    `TL_TRACE_IMPORTS=1` run shows `pthread_exit` intercepted (never the
    generic host-call log line).
11. **Regressions.** Full `make test` green: existing `thread_test` sums
    (406/3003, counter 20000), atexit/`pthread_once`/qsort guests sharing
    `run_guest_fn2` and now the depth counter.

## 7. Implementation checklist (all `src/tl.c` unless noted)

1. Forward-declare/move `ThreadCtx`; add `tl_self_ctx`, `tl_nested_depth`
   beside `cpu`; add `static ThreadCtx g_main_ctx` and `tl_cur_ctx()` (§3.1).
   Coordinate with `agents-node/12` §9.1 / `agents-next/42` WK2 — same code.
2. Bump `tl_nested_depth` around `run_interp()` in `run_guest_fn2`, and
   around each initializer `run_interp` in `run_mode`.
3. `guest_thread_entry`: set `tl_self_ctx = ctx` before setup; epilogue per
   §5 (capture-first already correct — keep; swap in `tl_drain_thread_exit`;
   clear `tl_self_ctx` after drain; add `remove_region_range`).
4. `run_mode`: `tl_self_ctx = &g_main_ctx` after `memset(&cpu, …)`, before
   the initializer loop. Never link/free `g_main_ctx`.
5. Add `tl_drain_thread_exit()` (§5) with the TLV loop; the
   `tl_drain_thread_keys` call line is added by `agents-node/12` — no stub
   function in this change.
6. Replace the `pthread_exit` intercept per §3 (trace lines under
   `g_trace_imports` only).
7. Tests per §6 (`tests-src/thread_test.c` and/or new fixture + `Makefile`
   test line); audit per §6.10.

Landing order: 45 first is safe and independently valuable (fixes TLV-dtor
loss and the stack/ctx leaks today); 12 first is also safe (45 then only
replaces the intercept + epilogue drain call). No flag day either way.

## 8. Explicitly not doing / rejected

- **Drain-inline-then-host-exit** (run dtors in dispatch, then the current
  `pthread_exit`): runs guest code mid-`run_interp` on an interrupted host
  stack, still needs the epilogue duplicated or skipped for `munmap`/`free`,
  and keeps the §1.4 nested-corruption. The unwind gets all of it for one
  `cpu.pc = 0`.
- **Guest-frame unwinding / C++ stack destructors / EH cleanups on exit:**
  no guest unwinder exists; frames are abandoned exactly as on
  return-to-sentinel today. `pthread_cleanup_push/pop` has no intercept —
  when it lands, its handler stack lives on `ThreadCtx` and is drained in
  the §5 epilogue *before* TLS dtors (POSIX order); hook point noted, not
  built here. Cancellation likewise: a future `pthread_cancel` must funnel
  into this same depth/epilogue machinery, never host-cancel mid-dispatch.
- **`longjmp` to the epilogue:** a second jump-buffer class beside
  `g_fault_jb` (signal mask, nested `sigaction` reinstall, pool threads) to
  achieve what the next loop-top check already does.
- **Process `atexit` on thread exit:** wrong by POSIX for secondary threads,
  and for the main branch §3 documents the divergence instead of inventing
  semantics. `exit`/`_exit` intercepts are untouched by this change.
- **Fixing `ctx->host` publication race or `run_interp`'s discarded
  rc/truncated return:** noted where relevant (§3.1, §3 rules) as
  pre-existing; identification no longer depends on the race, and neither
  wart is this doc's to redesign (`agents-next/42` WK4 owns rc labelling).

**Open risks:** (a) main-thread host-`pthread_exit` process semantics vary
by OS version — §6.8 pins observed behaviour rather than asserting it;
(b) the nested-comparator `x0`-as-return artifact (§3) is observable by
guests that (UB-adjacently) call `pthread_exit` in callbacks — trace line
is the mitigation, a future agent may revisit if a real guest trips it;
(c) host-stack depth grows by one `run_guest_fn2` frame per nested drain
level — bounded by the drain caps, same as atexit drains today.

## 9. References

- `agents-node/12-pthread-keys.md`: §1.3 (bypass), §5.1 (epilogue is the
  choke point), §5.2 (this intercept, sketched), §5.3 (main ctx/drain sites
  not owned here), §5.4 (`tl_self_ctx`/depth/`Cpu` rules), §5.5 (drain
  algorithm this helper calls), §7 (rejected host-shim key), §8.2/§8.9 (tests
  this doc's §6.1 subsumes/partly duplicates — run both).
- `agents-node/11-tls.md` teardown (§5.5): TLV-then-keys order §5 encodes.
- `agents-next/42-worker-threads.md` §5.2/WK2 (shared `tl_self_ctx`), §5.3
  WK3 (secondary-thread `exit` routing, untouched here).
- `src/tl.c`: `host_call_dispatch` `pthread_exit`/`pthread_once` intercepts,
  `run_guest_fn2`/`run_guest_handler`, `drain_tlv_dtors` + `__tlv_atexit`
  intercepts, `run_interp` (`pc == 0` break), `guest_thread_entry`,
  `run_mode` initializer loop + return-from-main drain site,
  `add_region`/`remove_region_range`.
- `agents/09-threads-signals.md` §4.4 (exit-path table this implements for
  the arm64/Darwin guest).
