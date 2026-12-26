# 47 — Guest `abort()` / `_exit()` / `exit()` signal & code semantics: audit and passthrough spec

| | |
|---|---|
| Agent | 47/50 — abort/signal-reraise spec |
| Owns | The CLI (`tl.c`) termination surface for the noreturn libc family: `exit`, `_exit`/`_Exit`, `quick_exit`, `abort`, and raw `SYS_exit`. What is already correct, the gaps in the atexit drain that is already implemented, exit-code propagation, and the host-`SIGABRT` passthrough/reraise sequence — design and acceptance tests only, no code in this doc. |
| Parent docs | `agents-app/29-quit-exit.md` (the GUI termination design: origin enum §3.3, Tier-E interposition §6.1, landing pads §6.3, teardown choke point §9 — this spec is its CLI-current subset and does not re-decide it); `agents/08-libsystem-syscalls.md` §3 rows 1–3 (Tier E) and §5 smoke check 5; `agents-node/03-libuv-init.md` §6.3/§7/§8 (guest `sigaction`, `abort` generic verdict); `agents-next/42-worker-threads.md` §5.3 (WK3/WK4, exit-from-secondary-thread constraint) |
| Baseline note | Line numbers are the current working tree of `src/tl.c`. `29-quit-exit.md` cites an earlier tree (its `exit` interposition at "§6.1" is *already landed* here, at different lines); re-check by grep before implementing. |
| Out of scope | GUI quit/runloop mechanics and the §6.3 landing pad (`agents-app/29` owns; CLI has no parked runloop to unwind, §6 below); full guest `sigaction`/`signal` virtualization (`agents-node/03` §6.3, `agents/09` §7.5 — only the `SIGABRT` disposition interaction with `abort()` is pinned here); `fork()` child handler replay (`03` §6.2, `29` §6.4); `__cxa_finalize(dso)` filtering semantics beyond the note in §5 (G7) |

**Decision in one paragraph:** the exit-code core is already right and stays:
guest `exit(n)` drains the guest atexit list then host-`_exit(n)`, `_exit(n)`
is immediate host `_exit(n)`, and `main` return masks `x0 & 0xFF`. The work
is hardening around it: (1) give `abort()` an explicit tl intercept that
flushes, logs guest PC, forces `SIGABRT` to `SIG_DFL` and unblocks it, then
delegates the actual death to host `abort()` — real `WIFSIGNALED` status and
core eligibility preserved, `_exit(134)` only as the unreachable fallback —
instead of today's accidental generic passthrough; (2) route the two
remaining raw host `exit()` call sites (`SYS_exit` svc, armed memory-fault
paths) through the same `_exit` choke so *host* `atexit` handlers and host
stdio flush never run for a guest termination; (3) close the drain gaps:
capture handler return codes so a fault inside `atexit` supersedes the
original code, guard re-entrant `exit()` from inside a handler, run the
calling thread's TLS destructors on the `exit()` path, check the `malloc`
in `atexit_push`, and implement the missing `quick_exit`/`at_quick_exit`
list. No landing pad, no origin enum, and no runloop stop are introduced
here — those are `29`'s GUI machinery; CLI termination kills the host
process directly, and §6 states why that is sufficient for CLI.

---

## 1. Baseline audit: what `tl.c` does today (verified)

### 1.1 The atexit machinery (implemented)

| Fact | Evidence |
|---|---|
| Guest handlers are never registered with host `atexit`; they live in tl's own LIFO list | `AtexitNode{fn,arg,dso}`, prepend under `g_atexit_lock`, `tl.c:868-876`; comment at `:868` states the rule |
| Registration intercepts | `atexit` → push `{x0,0,0}`, `__cxa_atexit` → push `{x0,x1,x2}`, both return 0 to guest (`tl.c:1083-1084`); `__cxa_finalize(x0)` → filtered drain (`:1085`) |
| Drain is pop-under-lock, run-outside-lock, LIFO, interleaving-safe | `drain_atexit_filtered`, `tl.c:895-909`: repeatedly unlinks the head node matching the filter (all nodes when `dso_filter==0`), unlocks, runs it, frees it |
| Handlers run as guest code on a scratch stack | `run_guest_fn2`, `tl.c:883-893`: saves the global `cpu`, zeroes it, sets `sp` to a per-thread 8 MiB handler stack, `pc=fn`, `x30=0` (LR sentinel), runs `run_interp()`, restores `cpu`. **Its return code is discarded by the caller** (`run_guest_handler`, `:894`, `(void)run_guest_fn2(...)`) — gap G1 |
| TLS destructors (`__cxa_thread_atexit`/`__tlv_atexit`) have a parallel per-thread list | Registration `tl.c:1006-1012`; `drain_tlv_dtors` `:942-947`, same discard-the-result shape |
| `main`-return path drains both lists | `run_mode`: `if(rc>=0 && cpu.pc==0){ drain_atexit_filtered(0); drain_tlv_dtors(); }`, `tl.c:2726-2728`; `run_interp` returns `(int)(cpu.x[0]&0xFF)` at the `pc==0` break (`:1227`, `:2287`) |

### 1.2 The noreturn family today

| Entry point | Current behaviour | Where |
|---|---|---|
| Guest `exit(n)` (import) | Drain guest atexit (all), `fflush(NULL)`, host `_exit((int32_t)x0)` | `tl.c:1086-1091` |
| Guest `_exit(n)` / `_Exit(n)` (import) | Immediate host `_exit((int32_t)x0)`; no drain, no flush | `tl.c:1092` |
| Guest `main` returns `n` | `x0 & 0xFF` up through `run_mode` to `main` return; drain *after* `run_interp` returns (§1.1) | `:2287`, `:2726-2728` |
| Raw `svc` `SYS_exit` (nr 1) | **Host `exit((int)x0)`** — runs host atexit handlers, flushes host stdio | `svc_emulate`, `tl.c:611-615` |
| Guest `abort()` | **No intercept.** `resolve_symbol` `dlsym`s host `abort` (`:202`, `:231-241`); dispatch falls to the generic host call (`:1204`) | — (grep: no `"abort"` case in `host_call_dispatch`) |
| Guest `quick_exit(n)` / `at_quick_exit` | **No intercept, no list.** Generic host `quick_exit` would run *host* quick handlers | — (grep: no occurrence in `src/`) |
| `pthread_exit` | Host `pthread_exit`, untouched | `:1135` — correct, unchanged (§4.4) |
| Armed guest-memory fault (`rd_mem`/`wr_mem`/SIMD/atomic sites) | Diagnostic, then **host `exit(139)`** | `:130`, `:137`, `:1927`, `:1931`, `:1993` |
| Unarmed fault-handler delivery | `_exit(128+sig)` | `fault_handler`, `:54-56` |

Two consequences to note before designing anything:

- **The nostdlib test guests already exercise the worst path.**
  `tests-src/hello.c:37-41` (`TL_NOSTDLIB`) terminates via raw
  `svc 0x2000001` → `SYS_exit` → host `exit()`. It passes today only
  because tl registers no host `atexit` handlers of its own; the first
  dlopened framework that does will change guest termination behaviour.
- **`abort()`'s guest-visible status is accidentally correct.**
  `agents-node/03` §7/§8 already records it as "generic → host `abort` →
  `SIGABRT` death ✔". This spec does not change the status; it makes the
  path deterministic (flush, disposition, diagnostics, alias coverage)
  instead of depending on whatever the generic trampoline happens to do.

### 1.3 Exit-code propagation today

| Producer | Code reaching the parent | Masking |
|---|---|---|
| `exit(n)` / `_exit(n)` import | `n` truncated by host `_exit` to the low 8 bits in `waitpid` | `(int32_t)x0` cast at the intercept; full value never logged |
| `main` return | `x0 & 0xFF` (`:2287`) | Masked in `run_interp`; a guest returning 300 already yields 44 with no diagnostic |
| `SYS_exit` svc | Host `exit()` truncation | Unmasked `(int)x0` (`:615`) — inconsistent with the other two |
| Armed fault | `139` regardless of signal (`:130` etc.) | Hardcoded; a `SIGBUS` fault also reports 139, while the unarmed path reports `128+SIGBUS` = 135 (`:56`) |
| Step budget / unsupported insn | `124` / `126` returned from `run_interp` (`:1255`, `:2285`) | Only become the process code on the main-thread path; discarded on secondary threads (`guest_thread_entry` `(void)run_interp()`, `:2302` — `42` WK4 owns that) |
| Usage / load failures | `2` / `126` / `127` from `main`/`run_mode` | tl-internal, never guest-visible; unchanged |

---

## 2. Semantics contract (guest-visible, normative)

Native macOS behaviour is the contract; tl-internal codes from §1.3 are
the only exceptions, and they stay exactly as they are.

- **C1 — `exit(n)`** runs guest `atexit`/`__cxa_atexit` handlers LIFO,
  then the calling thread's TLS destructors LIFO (§4.3), then flushes
  streams, then terminates with `n`. It never returns to guest or host
  callee. `fflush` *after* the handlers is load-bearing: handlers may
  `printf` into buffered streams.
- **C2 — `_exit(n)`/`_Exit(n)`** terminates immediately: no handlers,
  no flush. Buffered guest output is lost, as natively.
- **C3 — `quick_exit(n)`** runs only `at_quick_exit` handlers LIFO; no
  atexit, no TLS dtors, no flush. (Currently unimplemented — §4.2.)
- **C4 — `abort()`** terminates by `SIGABRT` signal death: no atexit,
  no TLS dtors, no quick handlers run. Streams are flushed by tl
  explicitly (§3 step 2 — a deliberate pin; POSIX permits either, and
  the Tier-E row in `agents/08` already says "Flush, raise SIGABRT").
  The parent must observe `WIFSIGNALED` with `WTERMSIG == SIGABRT`
  (shell `$?` = 134), **not** `WIFEXITED` with code 134.
- **C5 — Codes >255 / negative** reach the parent as the low 8 bits
  (`exit(300)` → 44, `exit(-1)` → 255), as natively. tl masks once, at
  the choke point (§4.1), and if bits were discarded emits one stderr
  diagnostic carrying the exact guest value (`29` §3.1's rule, adopted
  for CLI): `tl-run: guest exit code 300 reported as 44`. No code
  numbers are reserved: guest `exit(139)` and a guest fault both
  surface as 139, disambiguated only by the diagnostic line.
- **C6 — Fault inside a handler** (atexit, TLS dtor, quick handler)
  supersedes the original termination: remaining handlers are skipped
  and the process ends with the fault's status (139/132-class), as a
  native crash inside `atexit` is a crash. §5 G1 implements this.
- **C7 — Termination from any guest thread** kills the whole process
  (native), with the C1–C4 handler rules applying to the *calling*
  thread's lists. The interpreter-state caveat is §6.2.
- **C8 — `pthread_exit` is not termination.** Thread death only;
  host `pthread_exit` passthrough unchanged (`:1135`), and it must
  never enter this spec's choke point.

## 3. `abort()`: intercept, flush, reraise

### 3.1 Why intercept at all, if generic passthrough already dies correctly?

Because "generic → host `abort`" has four uncontrolled variables:
(1) no diagnostic — a guest assertion abort and a host-library abort
are indistinguishable in tl's output; (2) flush behaviour is whatever
the host `abort` implementation does today, untested; (3) disposition
and mask are whatever the guest/host left installed — including a
guest-installed handler forwarded verbatim (`03` §6.3: host jumps into
arm64 bytes) or a blocked `SIGABRT`; (4) aliasing — if any earlier
registration binds the same host `abort` address under a different
name, dispatch-by-PC (`import_name_for_pc`, first match, `:252-259`)
can dispatch an `abort` call under that name and skip any name-based
intercept. The intercept pins all four; the death mechanism itself is
still host `abort()`.

### 3.2 The intercept (two layers, one function)

```c
/* resolve_symbol: "abort"/"_abort"/"__abort" (after leading-'_' strip:
   plain "abort") resolve to this stub, like _tlv_bootstrap at :206-208 */
static void tl_guest_abort(void) __attribute__((noreturn));

/* host_call_dispatch, adjacent to exit/_exit at :1086-1092, before generic */
if (!strcmp(name,"abort")) tl_guest_abort();
```

- Layer 1 (dispatch-by-name) is the primary path, consistent with
  `exit`/`_exit`. Layer 2 (the stub returned by `resolve_symbol`) covers
  a guest that `dlsym("abort")`s (`:1169-1174`) and calls the pointer
  directly, and any first-match aliasing in dispatch-by-PC. Unlike
  `exit`, `abort` takes no argument and needs no interpreter state
  beyond diagnostics, so a plain host stub is safe — this is the one
  member of the family that *can* be a real host function.
- The stub and the dispatch branch call the same function and never
  return. The generic path (`:1204`) must never be reached with the
  host `abort` pointer; `resolve_symbol` must not fall back to
  `dlsym(RTLD_DEFAULT, "abort")` for these names (deny-list precedes
  the generic resolution at `:231-241`, guest-first resolution at
  `:210-216` still wins if a *guest* library genuinely exports its own
  `abort` symbol — that is guest code and correctly runs as guest code).

### 3.3 `tl_guest_abort()` sequence (normative)

1. **Diagnose first, flush-safe.** One stderr line:
   `tl-run: guest abort() at pc=%#llx lr=%#llx` using the thread-local
   `g_cur_pc` (last guest fetch PC, `:124`/`:1256` — at dispatch time
   `cpu.pc` is the *host* abort address, useless) and `cpu.x[30]`.
   `stderr` is unbuffered by default, so this survives step 2.
2. **Flush guest streams**: `fflush(NULL)`. Guest `FILE*`s are host
   `FILE*`s today (identity mapping, `08` §2), so this is exact; if a
   guest `FILE*` table ever virtualizes streams, flush the mapped set
   instead — same call site, per `29` §8.2 ordering (handlers/flush
   before terminal restore; CLI has no terminal restore to order
   against). Risk accepted and documented: `fflush(NULL)` can block on
   a stdio lock held by another guest thread mid-`printf`; native
   `abort()` avoids the question by not flushing. Bounded, rare, and
   the alternative (losing asserted diagnostics' buffered context) is
   worse for a translator whose job is diagnosability.
3. **Run nothing else.** No `drain_atexit_filtered`, no
   `drain_tlv_dtors`, no quick list. This holds even when `abort()` is
   called from inside an atexit handler during a drain — remaining
   handlers are skipped (C4/C6).
4. **Force the death.** Save-and-set: query the current `SIGABRT`
   disposition, install `SIG_DFL`, unblock `SIGABRT` in the calling
   thread (`pthread_sigmask(SIG_UNBLOCK, …)` — a guest that blocked
   it via the generic, working `pthread_sigmask` passthrough,
   `03` §6.4, must still die), then call host `abort()`. Delegating
   the multi-stage POSIX sequence (raise; if a handler catches and
   returns, re-raise under `SIG_DFL`; final `_exit`) to host `abort()`
   is deliberate passthrough, not reimplementation.
5. **Fallback only**: if host `abort()` ever returns, `_exit(134)`
   (128+`SIGABRT`), with the step-1 diagnostic already emitted. This
   path loses core-dump eligibility; it exists so the stub is
   genuinely noreturn, and any test hitting it (§7) is a failure.

Phase-2 disposition honoring (when `sigaction` virtualization from
`03` §6.3 / `09` §7.5 lands, **not** MVP): if the guest-virtual
`SIGABRT` disposition is a guest handler, deliver it first by running
the handler via `run_guest_fn2` at the abort call site; if it returns,
continue at step 4. If the virtual disposition is `SIG_IGN`, POSIX
still requires death — step 4 applies unchanged. Until then, a
guest `SIGABRT` handler installed through the generic passthrough is
in the host domain and step 4's forced `SIG_DFL` deliberately
overrides it; that is the documented MVP deviation, and it is strictly
safer than the status quo (host executing arm64 bytes).

### 3.4 What stays passthrough

- **`raise(sig)` / `kill(getpid(), sig)` / `pthread_kill`** for
  `sig != SIGABRT`: generic host passthrough, default-disposition
  death is signal death natively and here. No new machinery; only
  `abort()` gets the guarantee-of-death semantics (C4).
- **Host-internal aborts** (dlopened framework calling libc `abort`,
  `___stack_chk_fail`, fortify failures — cf. `agents-app/06` §4 rows
  for `_abort`/`__chk_fail` in the GUI design): unreachable by any
  guest-name intercept (dyld two-level namespacing, `29` §7.2's honest
  limitation). They die by real `SIGABRT` with no tl diagnostic —
  accepted, and correctly attributable in tests as "not a guest
  `abort()` call" only by the absence of the step-1 line.
- **Signals delivered to tl itself** (`SIGINT`/`SIGTERM`/`SIGHUP`):
  today default-disposition death, no guest handlers run — correct
  CLI behaviour. The GUI consult-delegate-then-reraise sequence is
  `29` §3.2 and is not imported here.

## 4. `exit` / `_exit` / `quick_exit`: choke point and propagation

### 4.1 One host-side terminator

```c
static void tl_terminate(int32_t code);   /* noreturn */
```

masking the `29` §3.1 way (log full value if `code & ~0xFF` discards
bits or `code < 0`), then `_exit(code & 0xFF)`. Callers, migrated in
one change: guest `exit` (`:1090`, after drain+flush), guest `_exit`
(`:1092`), `SYS_exit` (`:615`, switching host `exit` → this — the
nostdlib guests keep working, §1.2), the armed-fault sites
(`:130`, `:137`, `:1927`, `:1931`, `:1993`: `exit(139)` → `_exit`
semantics via this helper, preserving the `139` value for `SIGSEGV`;
the `SIGBUS`-reports-139 inconsistency in §1.3 is *not* silently
"fixed" here — it is a codes-table decision for `29` §3.1's owner,
recorded in §8), and the aborted-handler supersede path (§5 G1).
`run_interp`'s return-code path (`124`/`126`/masked `x0`) is **not**
routed through it: those return to `run_mode`/`main` normally, as
today, because no guest handler semantics attach to them.

### 4.2 `quick_exit` (new, small)

Mirror the atexit list with a second guest list
(`at_quick_exit` registration intercept beside `:1083`; also accept
the `__cxa_at_quick_exit` spelling if a guest binds it — audit at
implementation time via `tl-list-imports` on a test guest, do not
assume). `quick_exit(n)` intercept (beside `:1086`): drain *only* that
list LIFO (reuse `drain_atexit_filtered` shape or a sibling drain),
skip atexit/TLS/flush entirely, `tl_terminate(n)`. Handler-fault
supersede (C6) applies identically. There is no Darwin guest-visible
difference between `_exit` and `_Exit`; both already map to `:1092`.

### 4.3 Ordering on the `exit()` path (pins today's implicit order)

1. Guest `atexit`/`__cxa_atexit` LIFO (all DSOs — `filter==0`).
2. Calling thread's TLS destructors LIFO (**new**: today only the
   `main`-return path at `:2727` drains them; a guest whose `main`
   calls `exit()` instead of returning currently skips its own
   main-thread TLS dtors — gap G3). Other threads' TLS dtors do not
   run, natively.
3. `fflush(NULL)` (host streams; mapped-set caveat of §3.3 step 2).
4. `tl_terminate(code)`.

### 4.4 Unchanged

`pthread_exit` (`:1135`) stays a host passthrough and never touches
the drain or the choke point. `__cxa_finalize` filtered drain
(`:1085`) stays as-is (§5 G7 note). `main`-return drain (`:2727`)
stays — it is what makes crt-less `LC_MAIN` guests' handlers run, and
it is idempotent against a guest libc that already drained via its
own `exit` call (the list is popped empty; §1.1).

## 5. Atexit drain audit: gaps

| # | Gap | Evidence | Fix (this spec) |
|---|---|---|---|
| G1 | **Handler fault silently swallowed.** `run_guest_fn2` discards `run_interp()`'s return; a faulting/unsupported handler (→ host `exit(139)` today, or a silent 126) lets the drain continue with the *next* handler and the original exit code | `:889`, `:894`; fault sites §1.2 | Capture the segment result in `run_guest_handler`/`drain_tlv_dtors`. Fault-class results (139/132/126/124) supersede per C6: stop draining, diagnose with the handler's `fn`, terminate via §4.1 (or signal reraise for fault-class, per `29` §3.1 table). A handler ending `pc==0` normally is the only continue case |
| G2 | **Re-entrant `exit()` from a handler** recurses the drain (nested `run_guest_fn2`), then the innermost host `_exit` wins mid-unwind; outer frames abandoned with the global `cpu` save/restore stack interleaved | `:1086-1091` reachable from any handler via `:889` | Drain-in-progress guard (atomic/flag, set for the whole drain, cleared only on the normal-return path): a nested `exit(n)` skips draining and goes straight to `tl_terminate(n)` with a one-line diagnostic. C11 makes this UB natively; bounded-and-logged beats recursive. Nested `_exit`/`abort` need no guard — both already terminate immediately and correctly skip remaining handlers |
| G3 | **`exit()` path skips TLS dtors** (see §4.3) | `:1086-1091` vs `:2727` | §4.3 step 2 |
| G4 | **`atexit_push` unchecked `malloc`** — NULL deref on OOM is a host `SIGSEGV` death (wrong signal, wrong domain) instead of a guest-visible registration failure | `:873-876` | Check; on failure return nonzero in guest `x0` and set host `errno=ENOMEM` (guest `__error` is the host TLS cell today, `03` §7), matching `agents-app/06` §4. Registration after drain starts is *not* special-cased: the drain loop pops until empty, so a handler registering a new handler runs it — pin that as chosen semantics (glibc-compatible) and cover it in §7 |
| G5 | **`SYS_exit` and armed faults use host `exit()`** — host handlers/stdio of the *host* domain run for guest deaths, and masking differs per site (§1.3) | `:615`, `:130` et al. | §4.1 migration; this is the single highest-value audit fix |
| G6 | **No `quick_exit` list** (§4.2) | §1.2 | New list + intercept |
| G7 | **`__cxa_finalize(NULL)` drains plain `atexit`** because `dso==0` is both the null filter and the plain-atexit DSO tag (`:1084` pushes `dso=0`; `:901` treats filter 0 as match-all). Mostly harmless (dyld's null-finalize is match-all), but a *per-DSO* finalize for DSO 0 is indistinguishable | `:895-909` | Document, don't change in this spec: splitting the sentinel (`filter_active` flag) is a loader-semantics decision belonging with `06-dyld-stubs`; list it in §8 so it isn't rediscovered as a bug |

What is **not** a gap, verified: LIFO order (prepend + pop-head);
filtered drain preserving relative order; handlers running outside
`g_atexit_lock` (a handler may itself call `atexit`/`exit` without
self-deadlock — G2's guard handles the semantics, the lock is already
safe); per-thread handler stacks (`_Thread_local g_handler_stack`,
`:872`) — the *stack* is per-thread even though `cpu` is not (§6.2).

## 6. Threading & GUI boundaries (why no landing pad here)

### 6.1 CLI needs no `siglongjmp` pad

`29` §6.3's landing pad exists because a GUI guest thread is parked
inside a host runloop that must be *unwound into*, not just killed.
CLI `tl` has no such frame: every path in §4 ends in host `_exit` or
host `abort()` from wherever the guest call occurred — including
nested cases that already work today (`exit()` from a qsort comparator
via `guest_qsort_thunk` → `run_guest_fn2` → intercept → `_exit`).
Abandoning interpreter frames on process death is sound; resuming
them would be the bug. If/when the GUI smoke path (`README`: `.app`
bundles run CLI-style today) grows a real runloop owner, `29` §6.3
supersedes this section wholesale.

### 6.2 Secondary-thread `exit()`/`abort()` — semantics pinned, mechanism deferred

Native semantics (C7) already happen outcome-wise: a secondary
thread's `exit(n)` drains (on that thread) and host-`_exit`s;
`abort()` dies by signal from any thread. The hazard is the single
global `cpu` (`guest_thread_entry` memsets it per thread, `:2297`;
`run_guest_fn2` saves/restores it, `:885-891`): two threads draining
concurrently corrupt each other's saved state in the window before
`_exit`. Per-thread `CpuState` (`42` WK1–WK3, `29` §6.4) is the real
fix and is **not** this spec's to build. This spec pins only:
(a) the §5 G2 drain guard is process-wide atomic, so at most one
thread drains — a second thread's `exit(n)` during a drain goes
straight to `tl_terminate` with *the winner's* code only if a winner
is already published, else its own `n` (first-to-`tl_terminate` wins
the process; loser code is lost, as natively when two threads race
`exit`); (b) `abort()` needs no guard — first `raise` kills all.
`42` §5.3's WK3 fixture (worker `process.exit` must never reach this
intercept) remains the guardrail that Node workers don't trip (a)
accidentally.

## 7. Acceptance tests

Fixtures follow the existing pattern (`tests-src/*.c` → `testdata/`
by the Makefile loop, `:22`); signal assertions need a `waitpid`
harness — a small host-side C driver (or shell `$?` plus `WIFSIGNALED`
via a Python `subprocess`/`os.waitpid` wrapper) is part of the test
deliverable, since the Makefile's current invocations only see `$?`.
`make test` stays green throughout; hello/fib/args/malloc/thread and
the nostdlib variants byte-identical.

1. **`exit(n)` drain + flush (regression-pin of `:1086-1091`, `08` §5.5):**
   guest registers three `atexit` handlers writing markers, `printf`s
   without newline, `exit(3)`. Assert markers in reverse registration
   order, buffered output present, parent status `WIFEXITED/3`.
2. **Code truncation (C5):** `exit(300)` → status 44 and the
   full-value diagnostic line; `exit(-1)` → 255 likewise. `main`
   returning 300 → 44 (existing `:2287` behaviour, now diagnosed).
3. **`_exit` immediacy (C2):** `atexit` marker and buffered `printf`
   **absent**, status 7.
4. **`abort()` signal death (C4, the headline test):** guest
   registers an `atexit` marker, buffered-`printf`s, calls `abort()`.
   Assert parent sees `WIFSIGNALED && WTERMSIG==SIGABRT` (not exited
   134), marker **absent**, buffered output **present** (§3.3 step 2),
   diagnostic line carries the guest `abort` call-site PC. Shell
   cross-check: `$?` = 134.
5. **`abort` under blocked signal:** guest `pthread_sigmask`-blocks
   `SIGABRT`, then `abort()` → still signal death (§3.3 step 4).
6. **`abort` via `dlsym`:** guest looks up `"abort"` and calls through
   the pointer → same assertions as (4) (stub layer, §3.2).
7. **`abort` from a secondary thread** → signal death; marker absent.
8. **`abort` inside an atexit handler:** earlier-registered handler
   runs, aborting handler runs, later one does not; signal death.
9. **`exit` inside an atexit handler (G2):** guest handler calls
   `exit(9)`; outer code was `exit(3)`. Assert process ends 9, no
   hang, diagnostic names the re-entrant call, remaining handlers
   after the aborting one are skipped.
10. **Fault inside an atexit handler (G1/C6):** handler dereferences a
    null guest pointer. Assert status 139, remaining handlers skipped,
    diagnostic names the handler `fn` — *before* the fix this test
    demonstrates the swallow (continues draining, exits 3).
11. **`quick_exit(5)` (C3):** `at_quick_exit` marker present,
    `atexit` marker absent, buffered stdout absent, status 5.
12. **TLS dtor on `exit()` path (G3):** `__cxa_thread_atexit` handler
    on the main thread + `exit(2)` (not return) → marker present.
    Regression: same guest returning from `main` still runs it (`:2727`).
13. **`SYS_exit` nostdlib path (G5):** existing `*.nostdlib.arm64`
    guests exit with their current codes (hello = 7 per `README`);
    add a host-`atexit`-sentinel check if feasible — a tl test build
    registering a host `atexit` marker must **not** see it run.
14. **Late registration during drain (G4 pin):** first handler
    registers a new handler; assert the new one runs (LIFO head) before
    termination.
15. **Phase-2 gated (expected-fail until §3.3's virtual disposition):**
    guest `sigaction(SIGABRT, guest_handler)`; handler writes a marker
    and returns; `abort()` → marker present **and** still signal death.
    Marked `XFAIL` with a pointer to `03` §6.3; flipping it is that
    milestone's acceptance, not this one's.

## 8. Risks, sequencing, open questions

| # | Item | Handling |
|---|---|---|
| R1 | `fflush(NULL)` deadlock with a co-thread in stdio (§3.3 step 2) | Accepted/documented; alternative (flush only stdout/stderr FILEs) noted if a hang is ever observed in tests |
| R2 | Forcing `SIG_DFL` for `SIGABRT` overrides a *host* crash-handler installed by a dlopened framework (e.g. Node/V8 crashpad-style) — process is dying by guest `abort()` regardless, so only the crash *report* is lost | Accepted: guest intent wins; host-internal aborts (§3.4) still reach framework handlers because they don't pass through tl |
| R3 | Two threads racing `exit` — loser code lost (§6.2) | Matches native race outcome; diagnostic at least names the winner |
| R4 | `SIGBUS` armed faults report 139 not 135 (§1.3) | **Open, not decided here:** changing it alters codes `29` §3.1 already published for GUI; file as a codes-table question against `29`, this spec only unifies the mechanism (`_exit` vs `exit`) |
| R5 | G7 sentinel conflation (`__cxa_finalize(0)`) | Deferred to loader semantics (§5); no behaviour change in this spec |
| R6 | Guest `abort` symbol *defined by a guest library* shadowing host abort (§3.2 guest-first) | Correct by construction — it's guest code; verify `resolve_symbol` order `:210` before `:231` is preserved |

Sequencing: §4.1 + G5 migration and §3 (abort intercept) are
independent, small, and landable in any order; G1 (capture handler
rc) should land with or before G5 since both touch the fault-status
story; `quick_exit` (G6) is standalone. None of it gates or is gated
by `29`'s GUI work, except that `29` §3.3's origin enum, when landed,
names exactly these producers (`GUEST_EXIT_CALL`, `GUEST__EXIT`,
`GUEST_ABORT`) — the diagnostic lines pinned here (`origin=…` in `29`
§3.1's format) should be emitted only once the enum exists, to avoid
printing a format `29` then changes; until then the plain-English
lines of §3.3/§4.1 are the interim form.
