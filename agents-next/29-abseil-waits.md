# 29 — Abseil synchronization waits under `tl`: `Mutex` / `once_flag` / `spinlock_wait` / Mach semaphores

| | |
|---|---|
| Agent | 29/50 — `agents-next`, Abseil synchronization execution under `tl` |
| Scope | `absl::Mutex`/`CondVar`/`Notification`, `absl::call_once`/`LowLevelCallOnce`, `SpinLock`, `libabsl_spinlock_wait` delays, Mach semaphore waits |
| Supersedes | `agents-node/15-abseil-init.md` §2, §3, §5.1–§5.2 (blockers there are now fixed in `src/tl.c`; §15's waiter-selection and zoneinfo findings stand). Related: `agents-node/09-atomics.md` (design, not all of it landed as written), `agents-node/10-mutex-condvar.md` §2/§5, `agents-node/11-tls.md` (design; first implementation has since landed, §3.2) |
| Evidence | Current `src/tl.c` (atomics dispatch ll. 1944–2099, host-call gate ll. 948–1207, import lookup ll. 1228–1245, TLV bootstrap ll. 918–947/1002–1012); throwaway arm64 probes compiled and run under the current `./tl-run` for this doc (§6) |

**Verdict up front:**

1. **Guest atomics are implemented.** The `exit(126)` blocker from agent 15 is gone:
   the exclusive/acquire-release/CAS/AMO classes decode at `src/tl.c:1944–2099`,
   *before* the generic load/store arm at :2100 (so the AMO misdecode-as-load from
   agent 09 §0 is also fixed). Every op executes as a host `__atomic_*` builtin
   with `__ATOMIC_SEQ_CST` on the guest word used directly as a host pointer —
   hardware-coherent with host imports touching the same word, which is exactly
   what Abseil's fast paths need. Verified live: `CASAL`, `LDADDAL`, `SWPAL`,
   `LDAR`, `STLR`, `LDAPR`, threaded `atomic_fetch_add` with exact totals (§6).
2. **`absl::Mutex`/`call_once` need no Abseil-specific shim in `tl`.** The guest
   code runs interpreted: CAS fast path in the interpreter, contended path parks
   on the `PthreadWaiter`'s embedded `pthread_cond_t` via the generic host-call
   gate on guest memory at its identity VA (agent 10 §2). The one hard rule
   remains agent 10 §5.2(c): Abseil synchronization objects are guest-only —
   never resolve `absl::Mutex`/`SpinLock` symbols to a host copy. The former
   guest-TLS exposure for `ThreadIdentity` is mitigated by the now-landed
   `_tlv_bootstrap` emulation (§3.2), pending full qualification.
3. **Mach semaphore waits work via generic host calls — no intercept, none needed.**
   `mach_task_self`, `semaphore_create/wait/timedwait/signal/destroy`,
   `mach_timebase_info`, `mach_wait_until` are not special-cased in
   `host_call_dispatch`; they trampoline as ordinary host imports with argument
   registers passed through unchanged. Ports are integers stored in guest words;
   the wait blocks the interpreting host thread (the guest thread's 1:1
   counterpart), which is the correct semantics in-process. The prerequisite
   fix from agent 15 §5.2 also landed (canonical registered fn instead of
   `pc & ~1`, `src/tl.c:1231–1241`), which is what makes the odd-address
   shared-cache trap stubs (`semaphore_wait …14f`, `mach_timebase_info …e43`)
   callable at all. Probe-verified end to end (§6).
4. **`spinlock_wait` behavior is unchanged POSIX polling, and `tl` handles it by
   doing almost nothing.** Darwin `spinlock_posix.inc`: loop 0 nothing, loop 1
   `sched_yield()`, loop ≥2 `nanosleep` (128 µs doubling to ~2–4 ms, LCG-jittered);
   `SpinLockWake` is a no-op. Both calls are generic host imports with the
   `timespec*` in guest memory at its identity VA; no wake plumbing through the
   interpreter is required because waiters re-read the lock word every ≤4 ms.
5. **One real defect remains, in the LL/SC fallback path only:** the exclusive
   monitor does not bump its generation counter on a successful `STXR`, so two
   guest threads can both hold a "valid" reservation on the same word and both
   succeed — a 4-thread × 20k LDXR/STXR counter probe loses ~3/4 of its updates
   (21,224 and 22,723 of 80,000 in two runs, §6). Abseil's Apple-clang build uses
   LSE atomics (`CASAL`/`SWPAL`/`LDADDAL`), not LL/SC loops, so the sync fast
   paths in verdict 1 are unaffected; the bug bites baseline/hand-asm LL/SC
   guests. Fix is ~3 lines (§2.3). Secondary divergences (coarse global generation,
   `pthread_once` shadow cap, no fault guard on some atomic forms) are listed
   in §2.3/§7.

---

## 1. What Abseil synchronization is made of (Darwin build)

Unchanged from agent 15 §2.1 — restated here so this doc stands alone:

- **`absl::SpinLock`** (`libabsl_base`): one `atomic<uint32_t>` word. clang
  spells lock as exchange-acquire (`SWPAL`), spin as relaxed `LDR` (+ `YIELD`),
  unlock as `STLR WZR`. Contended spinning delegates to `SpinLockDelay`.
- **`absl::call_once`** is header-inline on a `SpinLockWait` state machine
  (control word `0 → kOnceRunning → kOnceDone`): first caller CASes to
  `kOnceRunning` and runs the init fn; others poll through `SpinLockDelay`
  until `kOnceDone`. It does **not** use `pthread_once`.
  `LowLevelCallOnce` is the same with `SCHEDULE_KERNEL_ONLY` (yield/sleep
  flavor). `std::once_flag`/`std::call_once` in guest libc++ *does* bottom out
  in `pthread_once` — a distinct path, §3.3.
- **`absl::Mutex`** (`libabsl_synchronization`): one `atomic<intptr_t> mu_`.
  Fast path: CAS `0 → kMuWriter`. Contended: the word becomes
  `PerThreadSynch* | kMuWaiter | flags` (identity pointer with low flag bits
  overlaid; identities are 256 B-aligned, agent 10 §5.2(b)), brief spin, then
  sleep in a per-thread `Waiter`. Darwin selects **`PthreadWaiter`** (no futex
  on macOS; Abseil does not enable `ABSL_HAVE_SEMAPHORE_H` on Apple):
  an embedded `pthread_mutex_t` + `pthread_cond_t` inside the
  `ThreadIdentity`, parked in `pthread_cond_wait` /
  `pthread_cond_timedwait_relative_np`. `CondVar` is the same trick on `cv_`;
  `Notification` is `Mutex`+`CondVar`+`atomic<bool>`; reader/writer flavors
  share the word's flag bits.
- **`libabsl_spinlock_wait`**: `SpinLockWait(transitions[])` drives the word
  through a state table with CAS; the delay/wake extension points
  (`AbslInternalSpinLockDelay/Wake`, weak) default to the POSIX polling loop
  in §4. No Mach calls in this file at all (agent 15 §3.2).

So every interesting Abseil sync operation decomposes into three `tl` layers:
guest atomics (fast path/state machine), spin delays (host `sched_yield`/
`nanosleep`), and leaf pthread cond waits (host libpthread on guest memory).
Sections 2–5 take them in that order.

## 2. Guest atomics as implemented (`src/tl.c:1944–2099`)

Dispatch sits before generic load/store (`:2100`), keyed on `(insn>>24)&0x3F`:
`0x08` = exclusive/acquire-release/CAS class, `0x38` with bit21=1 and
bits[11:10]=00 = AMO class (register-offset `LDR/STR` keeps its own arm, as
agent 09 §3.2 required). `Rn=31` is SP via `get_reg(rn,1,1)`; all sizes
1/2/4/8 B (`sz = 1<<asize`).

| Guest instruction | `tl` execution | Abseil use |
|---|---|---|
| `CAS*` single (all A/L) | `__atomic_compare_exchange_n(...,0,SEQ_CST,SEQ_CST)` per size (`:1953–1963`); observed word written back to `Rs` unconditionally, success detected by guest comparing `Rs` — the exact ARM contract | `SpinLock`/`Mutex` fast path, `call_once` state transitions, freelist |
| `SWP*` (`opc=8`) | `__atomic_exchange_n` SEQ_CST | spinlock exchange-acquire spelling |
| `LDADD/LDCLR/LDEOR/LDSET/LDSMAX/LDSMIN/LDUMAX/LDUMIN` (`opc=0–7`) | `__atomic_fetch_{add,and(~s),xor,or,max,min}` SEQ_CST (`:2034–2095`); old value → `Rt` (discarded for `ST<OP>`/`Rt=31` forms) | refcounts, `PerThreadSynch::state`, waiter counters |
| `LDAR` / `STLR` | `__atomic_load_n`/`__atomic_store_n` SEQ_CST (`:2000–2018`); `STLR` also bumps `g_store_gen` | `STLR WZR` unlock, seq_cst flag publication |
| `LDAPR` (`opc=12`) | **plain `rd_mem`** (`:2029–2033`), not a host atomic load — see §2.3 | Apple-clang's default acquire load (every `atomic_load(acquire)`) |
| `CASP` pair | compare/swap under a global `atomic_lock` `pthread_mutex_t` with `memcpy` (`:1964–1982`) | rare in sync code (single-word locks); V8 128-bit slots |
| `LDXR/LDAXR` / `STXR/STLXR` | simplified monitor, §2.3 | baseline (non-LSE) builds, hand asm |

Ordering note: the A/R bits are collapsed — everything is SEQ_CST. That is
strictly stronger than the guest encoding requires and matches the C11
contract clang compiled against (`LDAR`/`STLR` *are* clang's seq_cst
lowering); no correct guest program can depend on a weaker outcome being
observable. Agent 09 §5.1's warning is honored: RMWs are real host atomics
on the identity address, not load-check-store pairs under an interpreter
lock, so a host import doing a host atomic on the same guest word (e.g.
host libpthread's ulock CAS inside `pthread_mutex_lock`) stays coherent
with guest atomics on adjacent words and with the word itself where the
ABI is shared.

### 2.1 What this unblocks, concretely

- First `absl::call_once` / `LowLevelCallOnce` (every lazy Abseil init:
  `NumCPUs`, thread-identity setup, zone cache) — was `CASAL` → 126.
- `SpinLock` acquisition in any `Mutex`, the identity freelist, the zone
  map lock — was `SWPAL`/`STLR` → 126.
- V8/`libnode` inline `std::atomic` fast paths — same instructions.

### 2.2 Resolution of the load-bearing detail in CAS

`CAS` snapshots `Rs` (expected) and `Rt` (desired) via `get_reg` before the
host CAS, and writes the (possibly updated on mismatch) expected variable
back to `Rs` via `set_reg(rs,1,0,cur)` — including the `Rs==Rt` aliasing
case clang emits (`SWPAL W0,W0,[Xn]` shape, agent 09 §4). `STXR` status is
written zero-extended to `Rs` as a W register (`set_reg(rs,0,0,ok?0:1)`,
`:1996`). No atomic form touches NZCV. ✓

### 2.3 The exclusive monitor as built — and its defect

Current shape (`:1983–1999`): per-guest-thread `_Thread_local tls_res_addr/
tls_res_gen` (function-local statics, :1951); one **global** `g_store_gen`
counter bumped by plain stores (`wr_mem`, :133–135), `STLR` (:2015) and AMO
(:2096). `LDXR` records `{addr, gen}`; `STXR` succeeds iff addr matches and
gen is unchanged, checked and stored under `atomic_lock`.

Defects relative to agent 09 §6:

1. **A successful `STXR` does not bump `g_store_gen`** (direct `memcpy` at
   :1993, no fetch_add). Two threads' reservations on the same word therefore
   coexist: both `STXR`s pass the unchanged-gen check (serialized by
   `atomic_lock`, but generation-equal). Probe: ~21–23k of 80k updates survive
   (§6). This is a false-success — the one outcome LL/SC must never produce.
   Successful single `CAS` (:1953–1963) likewise doesn't bump the gen.
2. **`LDXR` snapshots the generation after the load** (:1987–1988), so a
   store racing between load and snapshot is recorded as already-seen.
3. **Generation is global, not per-granule** (agent 09's 16 B-granule table
   was not implemented): any guest store anywhere between `LDXR` and `STXR`
   spuriously fails the reservation. Safe (guest loops retry), but under
   heavy store traffic LL/SC loops retry-storm.
4. **No host-call epoch invalidation and no `CLREX` handling**: the
   thread-local reservation lives inside the decode branch and
   `host_call_dispatch` cannot clear it; `CLREX`/`DMB`/`DSB` all fall into
   the HINT NOP at :1262. A host call that stores to the reserved word does
   not invalidate — false success possible if host code races the sequence.
5. **`LDAPR` is a plain load** (`rd_mem`, :2030): correct word value on x86,
   but no compiler fence/acquire semantics in the interpreter itself. In
   practice the per-instruction `memcpy` through a function boundary makes
   reordering a non-issue at current speeds; noted, not fixed.
6. **Pair exclusives are not implemented**: `LDXP`/`LDAXP` (`Rs=31`) go to
   `undef` (:1965) — loud, fine. `STXP`/`STLXP` have `Rs=status≠31` and fall
   into the `CASP` branch (no `L`/`Rt2` check) — a latent misdecode, but
   unreachable from clang LSE codegen; only hand-asm/baseline pair loops hit
   it. `CASP` itself is atomic only w.r.t. other interpreter `CASP`/`STXR`
   ops (the `atomic_lock`); a plain guest `STR` or host atomic on the same
   16 B is not excluded (agent 09 §5.5 accepted residual risk).

**Smallest fix** (for whoever touches this next): in the `STXR` success
path, `__atomic_fetch_add(&g_store_gen,1,__ATOMIC_RELAXED)` inside
`atomic_lock` before clearing the reservation; snapshot gen *before* the
`LDXR` load; bump gen on successful `CAS`. That closes the probe failure;
per-granule generations and host-call invalidation remain optional hardening
from agent 09 §6. **Severity for Abseil: low** (Apple clang emits LSE for
`std::atomic` by default; LL/SC appears only in `-march=armv8-a`-style
baseline builds or hand-written asm). **Severity for such a guest: high** —
silent lost updates, worse than a trap.

### 2.4 Smaller divergences (all currently tolerable)

- **Fault guard:** `CAS`/`LDAR`/`STLR`/AMO dereference the guest address
  without the `sigsetjmp` guard `rd_mem`/`wr_mem`/`STXR` use — a wild atomic
  address crashes the host process instead of producing the guest-PC 139
  report. Natural alignment is likewise unchecked (x86 tolerates unaligned
  LOCK splits silently). Real sync words are always naturally aligned;
  treat as hardening TODO, not a blocker.
- **Barriers:** `DMB`/`DSB`/`ISB`/`CLREX`/`YIELD` are all NOPs (:1262; agent
  09 §5.3 proposed a seq_cst fence for `DMB`/`DSB` — not implemented). Safe
  today: x86 TSO + SEQ_CST atomics cover atomic-based sync; `DMB`+plain-`LDR/
  STR` sync relies on the interpreter's per-instruction locked-down `memcpy`
  accesses. Flag if a litmus failure ever appears.
- **`MRS` now writes the destination** (:1263–1271): `0` for ordinary system
  registers, per-thread calloc'd TCB for `TPIDR_EL0` (`tl_tcb_ptr`,
  `_Thread_local`, :172/:1267). Consequence: a hypothetical
  `ABSL_USE_UNSCALED_CYCLECLOCK=1` build would read `CNTVCT_EL0`/`CNTFRQ_EL0`
  as constant 0 (deterministic wrong clock, not stale garbage) — still off
  by default on Apple (agent 15 §3.2), and POSIX `spinlock_wait` never reads
  a cycle counter, so no sync path is affected.

## 3. `Mutex` / `CondVar` / `Notification` / `once_flag` execution

### 3.1 The two-domain walk

Contended `absl::Mutex::Lock()` under `tl`, layer by layer:

```
guest CAS mu_ 0->kMuWriter            interpreter: CASAL -> host __atomic_cxchg (SEQ_CST)
  contended: word := identity|kMuWaiter  (guest store through interpreter atomics)
  brief spin via SpinLockDelay         §4: sched_yield / nanosleep (generic host calls)
  PerThreadSynch::Wait / SemPost       guest code; identity from LowLevelAlloc arena
    pthread_cond_wait(cond, mutex)     generic host call :1204 on guest memory @ identity VA
      -> host libpthread ulock/psynch  blocks THIS host thread (guest thread 1:1, :1096ff)
  wake: signaler sets word + pthread_cond_signal (same gate) -> host thread wakes,
        returns into interpreter, re-CASes mu_ with guest atomics
```

Load-bearing invariants (agent 10 §3, restated because everything here hangs
on them): guest VA == host VA for the whole object (identity-mapped regions
plus host-heap pointers handed back unchanged); guest thread == host thread
for the whole hold (`pthread_create` intercepted 1:1, host `pthread_t`
leaked as the guest's); no TL lock held across the gate (an `atomic_lock`/
import lock held over `pthread_cond_wait` would self-deadlock every other
guest thread — the current code holds no such lock across :1204).

### 3.2 Identity allocation and TLS

`ThreadIdentity` objects come from `LowLevelAlloc` arenas: `mmap` in 64 KiB
chunks — the `mmap` intercept (:1049–1070) registers the returned range so
the interpreter can execute/read it — plus `sysconf(_SC_PAGESIZE)` as a
generic call. Arena chunks are page-aligned, so the 256 B identity alignment
(§1) holds by construction for this path; a guest `aligned_alloc(256)`
trampolined to host `malloc` keeps host alignment guarantees equally.
The embedded `PerThreadSynch` `pthread_mutex_t`/`pthread_cond_t` are
initialized by guest Abseil code through the same generic gate — sig
transitions, ulock vs psynch selection, misalign spill all inside host
libpthread (agent 10 §1–§2), byte-identical to native because the objects
literally are host objects.

On Apple, Abseil's identity pointer is a C++11 `thread_local`
(`USE_CPP11` mode, agent 15 §2.2). This was the top open risk in agent 15;
it has since been addressed in `tl` by the agent-11 design's first
implementation, now visible in the tree: `resolve_symbol` pre-seeds
`_tlv_bootstrap` to a TL host shim (:206–208 in the resolver), the dispatch
intercepts `_tlv_bootstrap` (:1002–1005) and `__tlv_atexit`/
`__cxa_thread_atexit` (:1006–1012), and `tl_tlv_bootstrap_impl`
(:918–938) maintains per-thread (`_Thread_local`) blocks keyed by image,
copies the template, runs `__thread_init` functions through the
interpreter, and drains registered destructors at thread exit
(`drain_tlv_dtors`, :942–947). That closes the *mechanism* gap; whether
multi-variable images, descriptor offsets beyond the first variable, and
destructor drainage are fully qualified is beyond this doc's probes —
treat first-contended-lock TLS as reduced-but-unqualified risk pending the
agent-10 §6H gate (§7).

### 3.3 `once_flag`: two different mechanisms, both now viable

- **`absl::call_once`** (the one Abseil itself uses): pure guest code —
  CAS state machine + `SpinLockDelay` polling (§1, §4). With CAS/`STLR`
  implemented it needs nothing from `tl` beyond §2. The polling design is
  `tl`-friendly: a waiter re-checks the word every ≤4 ms of *host* sleep
  with no wake plumbing.
- **`pthread_once`** (guest libc++ `std::call_once`, POSIX-mode code): still
  intercepted (:1013–1032), with a **shadow-state** design — a 1024-entry
  table keyed by control-word address, `g_pthread_once_lock` held across
  `run_guest_handler` (re-entrant on the same thread via `tl_once_depth`),
  guest control memory **never written** (pre-done state is adopted by
  reading `rd_mem(ctrl,8)==2`). Divergences to keep in view:
  - at 1024 distinct controls the shadow stops recording, and since `tl`
    never writes `2` to guest memory, init **re-runs on every call** past
    the cap — a latent correctness bug for once-heavy guests (cap is high;
    Node-scale guests unlikely to hit it, host libSystem internally uses
    its own);
  - the global lock serializes *all* `pthread_once` inits across guest
    threads (correct, head-of-line blocking only);
  - host-native libc++ calling `pthread_once` on a guest word bypasses the
    shadow entirely (mixed-caller hazard from agent 15 §2.3, unchanged).
  Abseil's own path does not touch this intercept.

## 4. `spinlock_wait` behavior under `tl`

`libabsl_spinlock_wait` on Darwin compiles `spinlock_posix.inc`:

| Loop | Guest behavior | `tl` mechanism | Effect |
|---|---|---|---|
| 0 | nothing (immediate re-CAS) | interpreter `CASAL` → host atomic | tightest spin; burns interpreter steps but no host call |
| 1 | `sched_yield()` | generic host import (:1204), no args | yields the host thread; the lock holder (another guest thread = another host thread) gets scheduled — progress |
| ≥2 | `nanosleep({0, SpinLockSuggestedDelayNS(loop)})`, 128 µs doubling to ~2–4 ms, LCG jitter (`delay_rand`, no host input) | generic host import; `timespec*` is a guest VA = host VA, read by host libc in place | blocks the interpreting host thread for true wall-clock duration; `EINTR` semantics propagate natively |
| wake | `SpinLockWake` default **no-op** | — | no futex/semaphore wakeup to route; waiters poll the word via `LDAR`/plain `LDR` |

Consequences worth knowing:

- **Wall-clock delays are honest.** Interpreter slowdown (~10–50×) reduces
  spin *iterations* per second but `nanosleep`/`sched_yield` sleep real time;
  a contended `call_once` waiter therefore still polls every ≤4 ms rather
  than every 4 ms × slowdown. What stretches is total guest work between
  polls, i.e. time-to-acquire under contention looks longer — latency, not
  incorrectness. Agent 15 §8.5's diagnostic stands: a `nanosleep` stream in
  `TL_TRACE_IMPORTS=1` = spinning waiter; silence = deadlock.
- **No wakeup bug class.** Because wake is a no-op upstream, `tl` needs no
  "signal the interpreter" plumbing; the poll loop is the design. If a
  consumer overrides the weak `AbslInternalSpinLockDelay/Wake` (some
  embedders inject a futex wake), that override is guest code and its
  syscalls would land in `svc_emulate`/generic imports — out of scope and
  loud, not silent.
- **`YIELD` in hand-written spin loops** is a HINT-space NOP (:1262) — correct;
  the loop still makes progress via the CAS/`LDR` re-check each iteration.

## 5. Mach semaphore waits via host calls on guest memory

There is **no Mach/semaphore intercept** in `host_call_dispatch`
(:948–1207): `mach_task_self`, `semaphore_create`, `semaphore_wait`,
`semaphore_timedwait`, `semaphore_signal`, `semaphore_destroy`,
`mach_timebase_info`, `mach_wait_until`, `mach_absolute_time` all resolve to
host libSystem symbols and trampoline through the generic arm (:1204,
`tl_host_call(fn, x0…x5, stack args)`). Why this is correct here:

- **Ports are values, not pointers.** `mach_task_self()` returns the *host
  process's* task port (`0x203` in agent 15's probe); `semaphore_create`
  returns a port *name* (integer) that guest code stores in a guest word and
  hands back to later host calls in the same process. Guest thread ↔ host
  thread is 1:1, so the task namespace is consistent for every call.
- **Waits block the right thread.** `semaphore_wait(sem)` blocks the
  interpreting host pthread in the kernel until signaled — exactly the
  guest thread that called it, no interpreter involvement. Same for
  `mach_wait_until(deadline)`. This is the same property the condvar path
  (§3.1) relies on.
- **Pointer args are identity VAs.** `mach_timebase_info(&tb)` writes two
  `uint32_t`s through a guest pointer the host dereferences directly;
  `semaphore_timedwait`'s by-value `mach_timespec_t` is 8 B (two `unsigned
  int`s): AAPCS64 passes it in `x1`, SysV in `rsi` — the generic register
  shuffle matches for this 2-word case (probe-verified, §6). Treat larger
  by-value Mach structs with suspicion; none are expected in sync paths.
- **Odd-address stubs are callable now.** Import lookup (:1228–1245): an
  exact-PC hit calls that fn; a `pc|1` tagged hit looks up `pc-1` for the
  *name* but calls the **canonical registered fn**. This is agent 15 §5.2's
  prescribed fix, landed as written. Agent 15's probe table (stock `tl`:
  `mach_timebase_info` 139, `semaphore_wait` 132 → fixed: 42) is superseded:
  the current binary passes the full sequence in one probe (§6).

Caveats, unchanged from agents 10/15: Mach port names are per-task — this
works *because* `tl` is in-process; any future out-of-process/helper mode
invalidates it wholesale. A guest must never pass a pthread mutex's ulock
word (agent 10 §1.3, @24 owner port) as a semaphore — that value is an
identity, not a usable right, natively or here. And Abseil itself still
issues **no** direct Mach semaphore calls on Darwin (§1): this surface
serves consumers/libc++ internals, not `libabsl_spinlock_wait`.

## 6. Verification (probes run for this doc; throwaway, repo untouched)

Arm64 guests (`clang -target arm64-apple-macosx13.0 -O2`), run under the
current `./tl-run`; exit code = guest `main` return (42 = pass). No
committed fixture covers atomics/Mach today (`tests-src/thread_test.c`
exercises only the host pthread-mutex path) — promoting this probe shape
into `tests-src/` is the obvious follow-up.

| Probe | Disassembly evidence (`otool -tvI`) | Result |
|---|---|---|
| Threaded mix: worker × 10k `atomic_fetch_add` + × 5k CAS-loop increments (release-store flag, acquire-load spin in main), `atomic_exchange` spinlock shape, `mach_timebase_info` + `mach_wait_until`, semaphore create/signal/wait/timedwait(1 ms → timeout)/destroy, `nanosleep`, `sched_yield` | `ldapr`, `ldar`, `swpal`, `stlr`, `ldaddal`, `casal` present | **42**, exact counters 10000/5000 — exercises `LDAPR` (plain-load arm), `LDAR/STLR`, `SWP` AMO, single-`CAS` writeback, odd-address Mach traps, semaphore round-trip, spin delays |
| LL/SC counter: 4 threads × 20k hand-asm `ldxr/add/stxr` increments | `ldxr`/`stxr` loops | **FAIL 2/2**: 21,224 and 22,723 of 80,000 (§2.3 defect 1) |

## 7. Risks / open questions

1. **Exclusive monitor false-success** (§2.3) — the only correctness defect
   found. One-line-class fix identified; LL/SC guests should be considered
   unsupported until it lands and the §6 probe passes. LSE guests (all
   Apple-clang Abseil) unaffected.
2. **Guest-TLS qualification for `ThreadIdentity`** (§3.2): the
   `_tlv_bootstrap` mechanism has landed, but contended-`Mutex` first-touch
   under threads still needs the agent-10 §6H gate (multi-offset descriptors,
   destructor drainage, create/join cycling) before it can be called closed.
   The §6G atomicity gate now passes for LSE code.
3. **`pthread_once` shadow cap** (§3.3): >1024 controls → init re-runs.
   Raise the cap or write-through on overflow; Abseil's own `call_once`
   does not use this path.
4. **Atomic fault/alignment hardening** (§2.4): wild or unaligned atomic
   addresses crash the host instead of a guest-PC 139; `DMB` fence and
   zeroed-`CNTVCT_EL0` clock are latent-only. None reachable from
   well-formed Abseil sync code.
5. **Out-of-process future** (agents 10/15): Mach ports, host `pthread_t`s,
   ulock/psynch words in guest memory, and identity VAs are all
   same-process facts. This doc's verdicts are void under any
   VA-translating or helper-process mode.
6. **Spin latency masquerading as hang** (§4): under interpreter slowdown a
   contended init-time spin can look wedged; `TL_TRACE_IMPORTS=1`
   (`nanosleep` stream) distinguishes it (§4, agent 15 §8.5).

## References

- `TranslationLayer/agents-node/15-abseil-init.md` — predecessor: waiter
  selection, `&~1` blocker (now fixed, §5), zoneinfo, `low_level_hash` (§6
  there; AES-NEON is outside this doc's scope).
- `TranslationLayer/agents-node/09-atomics.md` — encoding/decoding design;
  note §6's per-granule monitor and §5.3's barrier fences were **not**
  landed as designed (§2.3–2.4 here).
- `TranslationLayer/agents-node/10-mutex-condvar.md` §1–§3 (layout,
  ulock/psynch, invariants I1–I8), §5 (Abseil two-domain model, guest-only
  rule), §6G/H (qualification gates).
- `TranslationLayer/agents-node/11-tls.md` — guest TLV design; first
  implementation now in `tl.c` (§3.2), qualification still pending (§7.2).
- `TranslationLayer/src/tl.c` — `g_store_gen`/`wr_mem` :133–140; resolver
  TLV pre-seed :206–208; TLV bootstrap/destructors :918–947; dispatch
  intercepts (`_tlv_bootstrap` :1002–1005, `pthread_once` :1013–1032,
  `mmap` :1049–1070, `pthread_create` :1096ff); generic gate :1204;
  import lookup :1228–1245; HINT/`MRS` :1261–1271; atomics :1944–2099.

*End of agent 29. Only this file was written.*
