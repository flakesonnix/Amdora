# 13 — Signals: `signal` / `sigaction` / `sigprocmask` in Node + libuv

Status: **Design**. No code yet; §4 is the MVP to implement next.
Scope: an arm64 **Darwin** Node binary (guest libuv inside it) running
under current `tl` (x86_64 host, `src/tl.c`, single-file interpreter +
`host_call_dispatch` import marshaling).

Assumptions, stated once:

- Guest and host are both Darwin, so signal numbers and ABI structs are
  *identical* on both sides (verified against the macOS 15.5 SDK on
  this Intel host: `NSIG=32`, `SIGPIPE=13`, `SIGINT=2`, `SIGTERM=15`,
  `sizeof(sigset_t)=4`, `struct sigaction` = handler@0 (8 B),
  `sa_mask`@8 (4 B), `sa_flags`@12 (4 B), `sizeof=16`, on x86_64 and
  arm64 alike). No number/layout translation layer is needed — which
  makes the crash in §3 purely a *code-address* problem, not a data
  problem.
- Guest threads are already 1:1 with host pthreads (`pthread_create`
  intercept, `tl.c:864`, `guest_thread_entry`, `tl.c:1883`), each with
  a `_Thread_local Cpu`. "Guest thread" below = that host thread.
- Prior design this doc specializes: `agents/09-threads-signals.md`
  §7.5 (record registry, deliver between instructions, never install a
  guest handler as a host handler) and `agents-app/29-quit-exit.md`
  §3.2/§8 (host-signal teardown, terminal restore, re-raise). The
  Linux numbers in 09 do **not** apply here; Darwin numbers above do.

---

## 1. Where `tl` stands today

Three facts drive everything below (all in `src/tl.c`):

1. **Blind forwarding is the default path.** `host_call_dispatch`
   (`tl.c:817`) special-cases a handful of names (`pthread_once`,
   `qsort`, `atexit`, `exit`, `pthread_create`, … `tl.c:818–942`) and
   otherwise marshals `x0–x5` + stack window into `tl_host_call(fn,
   …)` (`tl.c:954–974`), where `fn` is the host libSystem `dlsym`
   result. `signal`, `sigaction`, `sigprocmask`, `pthread_sigmask`,
   `raise`, `kill` are **not** special-cased today → they take this
   path verbatim.
2. **The only host handlers `tl` owns are fault handlers.**
   `fault_handler` (`tl.c:54`) `siglongjmp`s to the armed `rd_mem`/
   `wr_mem` landing pad, else `_exit(128+sig)`. It is installed for
   `SIGSEGV`/`SIGBUS` at every `run_interp` entry (`tl.c:992–993`).
   There is no `SIGINT`/`SIGTERM`/`SIGPIPE` handler, no pending set,
   no safe-point check in the dispatch loop (`tl.c:994–1007`).
3. **A safe host→guest callback mechanism already exists** and is the
   delivery vehicle in §4: `run_guest_fn2(fn, a0, a1)` (`tl.c:785`)
   saves the whole `Cpu`, runs guest `fn` on a dedicated 8 MiB handler
   stack (`ensure_handler_stack`, `tl.c:779`) via a nested
   `run_interp`, then restores. Proven by `atexit`/`__cxa_atexit`
   recorded-then-drained (`tl.c:770–811`, with the explicit comment
   *"never register guest fns with host"*), by `pthread_once`
   (`tl.c:824`), and by the `qsort`/`bsearch` comparator thunks
   (`tl.c:812–844`). Signals are the same shape of problem
   (`atexit` is the exact precedent: record the guest fn, never hand
   its address to the host, invoke it from `tl` at a controlled point).

---

## 2. What Node/libuv actually calls

Node does not install guest signal handlers for the common JS
`process.on('SIGINT')` path directly — libuv does, one level down.
The call inventory, in startup→steady-state order:

### 2.1 Node startup: scrub dispositions, ignore `SIGPIPE`

Early in `main` exploration (`PlatformInit` in Node's `node.cc`),
Node walks signals `1 … <kMaxSignal` (skipping `SIGKILL`/`SIGSTOP`)
and installs, per signal:

```c
act.sa_handler = (nr == SIGPIPE || nr == SIGXFSZ) ? SIG_IGN : SIG_DFL;
sigaction(nr, &act, NULL);
```

(with newer variants preserving a pre-existing non-`DFL`/`IGN`
embedder handler instead of clobbering it — irrelevant under `tl`,
there is no embedder). Two consequences that matter:

- **`SIGPIPE` (and `SIGXFSZ`) are `SIG_IGN` for the life of the
  process** unless/until JS adds a `SIGPIPE` listener (§2.2). This is
  load-bearing: every failed `write()` to a closed pipe, and every
  `node … | head -1`, must surface as `EPIPE` to the caller, never as
  process death. Node docs state it flatly: *"`SIGPIPE` is ignored by
 
  default. It can have a listener installed." Older Node did the same
  with a direct `signal(SIGPIPE, SIG_IGN)`; the mechanism is identical.
- **Everything else is reset to `SIG_DFL` at startup**, including
  `SIGINT`/`SIGTERM`. Node installs no default handler of its own for
  them: the docs' *"default handlers … reset the terminal mode before
  exiting with 128+signal"* describes the OS default action observed
  at the shell, mediated by Node's exit path. So "Node's default
  SIGINT behaviour" under `tl` = guest-recorded `DFL` (§4.5), *not* a
  guest code pointer to preserve.

### 2.2 libuv: `uv_signal_start` → one host handler, self-pipe

Guest libuv (`deps/uv/src/unix/signal.c`) is the only component that
ever calls `sigaction` with a real function pointer:

- `uv_signal_init`/`uv_signal_start(handle, cb, signum)` (and
  `uv_signal_start_oneshot`, which adds `SA_RESETHAND`) insert the
  handle into a global RB-tree keyed by signum, lazily create a
  per-loop **self-pipe** (`loop->signal_pipefd`, non-blocking,
  close-on-exec, watched by the loop's I/O watcher), and — first
  handle for a signum only — call `uv__signal_register_handler`:
  ```c
  memset(&sa,0,sizeof sa); sigfillset(&sa.sa_mask);
  sa.sa_handler = uv__signal_handler;          /* guest arm64 fn */
  sa.sa_flags = SA_RESTART | (oneshot ? SA_RESETHAND : 0);
  sigaction(signum, &sa, NULL);
  ```
  Note: plain `sa_handler`, **not** `SA_SIGINFO`, mask = all signals,
  `SA_RESTART` always. `uv__signal_unregister_handler` (last handle
  stops) installs `SIG_DFL` and discards the old action.
- The actual host handler, `uv__signal_handler(int signum)`, does the
  textbook async-safe thing: takes a global signal lock, for every
  handle registered for `signum` `write()`s a `{signum, handle*}`
  message to that handle's loop pipe, bumps `caught_signals`, restores
  `errno`. Later, in `uv_run`, the loop reads its pipe
  (`uv__signal_event`) and calls `handle->signal_cb(handle, signum)`.
  The lock is bypassed if it would block (handler drops the signal) —
  standard signals coalescing is accepted throughout.
- Registration itself is race-guarded: `uv__signal_start` wraps tree
  mutation + handler install in `uv__signal_block_and_lock()`, i.e.
  `pthread_sigmask(SIG_BLOCK, <all>)` + a mutex, restoring the old mask
  after. This is the main `sigprocmask` traffic Node generates.

So the guest function pointer that reaches the host `sigaction` call
in the naive path is `uv__signal_handler` — arm64 code at a guest VA —
and the *only* guest code that ever runs in signal context in a
normal Node process is that one function (plus rare direct
`signal()`/`sigaction()` calls from native addons or embedded tests).

### 2.3 Node JS layer: `SignalWrap` → `uv_signal_start`

- First JS listener for a signal type (`lib/internal/process/
  signal.js:startListeningIfSignal`): creates one
  `internalBinding('signal_wrap').Signal` (a `uv_signal_t` wrapper,
  `wrap.unref()`ed so it never keeps the loop alive alone), sets
  `wrap.onsignal = process.emit(type, type)`, calls `wrap.start(nr)`
  → C++ `SignalWrap::Start` (`src/signal_wrap.cc`) →
  `uv_signal_start(&handle_, [](uv_signal_t*, int signum){ …wrap->
  MakeCallback(env->onsignal_string(), 1, &arg); }, signum)`.
  Further JS listeners for the same type are plain `EventEmitter`
  listeners — no extra OS watcher. Last listener removal →
  `wrap.close()` → `uv_signal_stop` → libuv installs `SIG_DFL` (§2.2).
- `SIGPIPE` drop-out race (known libuv/Node issue): when the last
  `SIGPIPE` listener is removed libuv restores `SIG_DFL`; Node would
  have to re-`SIG_IGN` afterwards, leaving a window where a write
  kills the process. §4.3's half-forwarding rule closes this window
  under `tl` for free.
- Special reservations: `SIGUSR1` starts the V8 inspector/debugger
  (a JS listener is possible but interferes); `SIGPROF` is refused
  while the inspector listens; `SIGWINCH` drives terminal resize.
  All arrive through the same `SignalWrap`/libuv pipe path — no
  separate mechanism to emulate.
- `process.kill(pid, sig)` in JS → `uv_kill` → host `kill(2)` on the
  guest pid (= `tl`'s pid). Under the naive path this either hits a
  guest-pointer host handler (§3) or the OS default action instantly,
  mid-host-call, instead of becoming a pending guest signal. §4 must
  intercept `kill`/`raise`/`pthread_kill` at the `tl` edge too.

### 2.4 `sigprocmask` / `pthread_sigmask` traffic

- libuv `uv__signal_block_and_lock` (above), threadpool start
  (worker threads block signals before their loop), and libuv's
  `uv_thread` helpers.
- V8/Node embedder code and native addons occasionally call
  `pthread_sigmask(SIG_BLOCK/SIG_UNBLOCK/SETMASK, set, oldset)` or
  plain `sigprocmask` directly (same single-threaded semantics on
  Darwin for the calling thread).
- No `signalfd`/`sigwait` on Darwin guest: delivery is handler- or
  mask-based only, which is exactly the model §4 implements.

---

## 3. Why naive forwarding crashes on delivery

Forwarding `sigaction(signum, guest_sa*, guest_old*)` to host
libSystem *succeeds silently* — worse than failing. Step by step:

1. Registration: host `tl_host_call` passes `x1` = guest VA of the
   `struct sigaction`. Guest load slide is a real host `mmap`
   reservation in the `tl` process, so the host kernel/libSystem
   trampoline happily reads the 16-byte struct (Darwin layout is
   identical, §0), takes `sa_handler` = guest VA of
   `uv__signal_handler`, and installs it as an **x86_64 host handler**
   behind the Darwin `sigtramp`.
2. Delivery: a terminal `Ctrl-C`, `kill -INT`, or `process.kill(self,
   'SIGTERM')` makes the kernel build an x86_64 signal frame on a
   host thread stack and jump to that guest VA to execute **arm64
   bytes as x86_64**. First bytes decode as garbage x86 → `SIGILL`,
   or a wild decode faults `SIGSEGV`/`SIGBUS`.
3. `tl` cannot recover: `fault_handler` (`tl.c:54`) only
   `siglongjmp`s when `g_fault_armed` (inside `rd_mem`/`wr_mem`);
   a delivery fault is not armed → `_exit(128+sig)` with no guest-PC
   diagnostic (`exit 139/132` masquerading as a guest crash). If it
   *were* armed by coincidence, it would `siglongjmp` into an
   unrelated memory-access landing pad. Either way the interpreter's
   `Cpu` (guest `pc/sp/x30`) was never consulted: the host signal
   frame (x86_64 `ucontext`, `siginfo` at `x86` offsets) is the wrong
   ABI for an `SA_SIGINFO` guest handler too — guest expects
   AAPCS64 `x0=signum, x1=siginfo*, x2=ucontext*` in arm64 registers.
4. Collateral variant: guest `sigaction(SIGSEGV|SIGBUS, …)`
   (V8's Wasm trap handler does exactly this) overwrites `tl`'s
   `fault_handler` install (`tl.c:992`) → `tl` permanently loses
   fault recovery for `rd_mem`/`wr_mem`, the one mechanism that turns
   guest typos into clean 139s. Registration "succeeds", damage is
   deferred to the next unrelated guest fault.
5. Mask variant: forwarded `pthread_sigmask(SIG_BLOCK, all)` blocks
   `SIGSEGV` on the interpreter host thread. A later genuine guest
   fault is then a blocked synchronous signal = undefined/hang
   territory, and `tl`'s own `SIGINT` had been blocked as a side
   effect of guest libuv's registration critical section.

The only registrations safe to forward verbatim are the two with no
code pointer: `SIG_DFL` (0) and `SIG_IGN` (1). §4 forwards `IGN`
(half-forwarding) and records everything else.

---

## 4. Emulation design (MVP): record, own the host handler, deliver at safe points

Principle (same as `atexit`, `tl.c:770`): **a guest function pointer
is never installed with the host kernel. `tl` records it, installs
its own tiny host handler whose only job is to make the signal
pending and wake the interpreter, and invokes the guest handler
from `tl` code — via the existing `run_guest_handler` — at points
where the guest `Cpu` is consistent.**

### 4.1 Guest registry (host-side, keyed by signum)

```c
typedef struct {
    uint64_t handler;   /* guest VA, or 0=SIG_DFL / 1=SIG_IGN   */
    uint32_t mask;      /* sa_mask, Darwin sigset_t (4 B)       */
    int      flags;     /* SA_RESTART/SA_RESETHAND/SA_SIGINFO…  */
} TlGuestSigAction;     /* index 1..31; [SIGKILL/SIGSTOP] = EINVAL */
static TlGuestSigAction g_guest_sa[32];        /* process-wide   */

/* per guest thread (ThreadCtx / _Thread_local cpu owner):        */
uint32_t tl_guest_blocked_mask;                /* sigprocmask    */
uint32_t tl_guest_pending_mask;                /* caught, undelivered */
```

- `handler` is stored/compared as a raw guest VA (`strip_pac` on the
  way in, `tl.c` has it). `0`/`1` are the `DFL`/`IGN` sentinels —
  unambiguous because guest code lives at slid VAs, never `0`/`1`.
- The registry is *guest-visible state*: `sigaction(..., old)` and
  `signal(...)` write it back into guest memory (§4.2). It must be
  consistent even for signals `tl` half-forwards, so there is exactly
  one source of truth.
- Pending is a bitmask, not a queue: standard Darwin signals are not
  queued by the kernel anyway, and guest libuv already coalesces.
  `si_pid`-grade origin info is dropped in MVP (a fixed 16-entry ring
  of `{signum,pid,code}` behind the same handler is the upgrade path
  if a `SA_SIGINFO` guest handler ever needs it — §4.5).

### 4.2 Intercepts in `host_call_dispatch` (before the generic path)

Add cases next to the `atexit` ones (`tl.c:851`), all reading/writing
guest memory through `rd_mem`/`wr_mem` (fault-checked):

| Import | Emulation |
|---|---|
| `sigaction` | Validate `1<=signum<32`, not `SIGKILL`/`SIGSTOP` → else `-1`/`EINVAL` (guest errno, §8). If `x1!=0`, copy the 16 B struct from guest addr `x1` (handler@0, mask@8, flags@12) into `g_guest_sa[signum]`, applying §4.3/§4.6 host-side rules. If `x2!=0`, write the *previous* recorded entry (translated back: handler VA as-is, mask, flags) to guest `x2`. Return `0`, `pc:=x30`. |
| `signal` | Sugar over the same registry: record `{x1, mask=∅ (BSD signal() semantics — Darwin `signal()` is BSD: handler persists, signal blocked during it), flags=SA_RESTART}`, return previous handler VA/`0`/`1`/`SIG_ERR(-1)`. This covers Node's startup `SIGPIPE` ignore and addon code. |
| `pthread_sigmask`, `sigprocmask` | Update *current guest thread's* `tl_guest_blocked_mask` per `how` (`SIG_BLOCK`/`UNBLOCK`/`SETMASK`), write old mask (4 B) to `x2` if non-NULL, return `0`/`EINVAL`. **Do not call the host `pthread_sigmask`** for guest requests (§4.4). After an unblock, run §4.5 delivery check. |
| `sigemptyset`/`sigfillset`/`sigaddset`/`sigdelset`/`sigismember`, `sigpending` | Pure guest-memory ops on the 4 B Darwin set: `sigfillset` is forwarded harmlessly today, but intercepting is trivial and keeps `sigpending` honest: return `tl_guest_pending`. Optional MVP; listing for completeness. |
| `kill`, `raise`, `pthread_kill`, `tgkill` | Do **not** forward to host `kill(2)` (that would deliver to the *host* disposition instantly, §3 step 2). Instead set the pending bit (respecting target thread for `pthread_kill`) and let §4.5 deliver at the next safe point. `kill(pid!=self)` where pid is another process: forward normally (not a guest signal). `raise(sig)` ≡ `kill(getpid(),sig)` from current thread. |
| `sigaltstack` | Record `{ss_sp, ss_size, ss_flags}` per guest thread; MVP usage = `ENOMEM`-free no-op returning 0. `SA_ONSTACK` delivery is deferred (§6) — recorded but not honoured, logged under `TL_TRACE_SIGNALS`. |

`sigaction` on `SIGSEGV`/`SIGBUS`/`SIGILL`: record (§4.6) but never
touch the host disposition — `tl`'s `fault_handler` stays installed.

### 4.3 `tl`-owned host handler + self-pipe

Installed once at startup (before guest entry, alongside the
`fault_handler` install), for every catchable signum `tl` manages
(§4.6 table). Async-signal-safe body only — no locks, no allocation,
no guest-memory access (the `fault_handler` discipline, agents/09
§7.1):

```c
static int g_sig_pipe[2];                    /* [0]=read [1]=write */
static volatile sig_atomic_t g_pending_bits; /* bit per signum     */
static void tl_host_sig_handler(int sig){
    int saved = errno;
    g_pending_bits |= (1u << sig);           /* sig_atomic_t store */
    unsigned char b = (unsigned char)sig;
    (void)!write(g_sig_pipe[1], &b, 1);      /* non-blocking, drop if full */
    errno = saved;
}
```

- Self-pipe created with `pipe()` + `O_NONBLOCK`/`FD_CLOEXEC` on both
  ends **before the guest starts**, mirroring libuv's own pipe
  (`§2.2`) one layer below it. Two honest costs: (a) it consumes the
  lowest guest-visible fds after 0/1/2, shifting guest fd numbering
  vs native Node by the pipe pair — fds are opaque to JS and node
  tests that hardcode fd 3 are already non-portable, accept and log
  under trace; (b) a guest `close()` of a guessed fd could close it —
  cloexec protects exec/inheritance, `dup2`-clobbering is a guest bug
  either way; MVP accepts this (same exposure as any `tl` internal fd).
- `sa_mask = sigfillset` (block all catchable while recording — the
  handler is three instructions), `sa_flags = 0`. Deliberately
  **no `SA_RESTART`**: this is what breaks a guest-hosted blocking
  call (`kevent`/`poll`/`read` inside a forwarded libuv `uv_run`)
  with `EINTR` so the interpreter regains control and §4.5 can run.
  The divergence — guest libuv installed its handler *with*
  `SA_RESTART` and expects syscalls to resume transparently — is
  mostly invisible because libuv's poll loop already retries on
  `EINTR`, and a spurious `EINTR` return to a guest `read()` loop is
  the documented POSIX alternative. Emulating true restart-on-return
  (retry the host call after delivery) is a follow-up, §7.
- **Half-forwarding rule for `SIG_IGN`:** when the guest records
  `SIG_IGN`, also install host `SIG_IGN` for that signum. `IGN` has no
  code pointer, cannot crash (§3), and gives correct host-layer
  semantics for free: a guest `write()` to a closed pipe executed
  *inside* `tl_host_call` generates `SIGPIPE` synchronously on that
  host thread — with host `IGN` it is suppressed and the host call
  returns `EPIPE` as the guest expects, even between safe points.
  When the guest later records any other disposition, reinstall
  `tl_host_sig_handler`. This is also what closes Node's
  `SIGPIPE`-listener-removal window (`§2.3`): libuv's `DFL` restore
  is recorded, but per the §4.5 default table the host stays `IGN`
  until the *default action* actually needs to fire.

### 4.4 Pending/blocked model

- Host mask stays **tl-owned and fixed**: managed signals unblocked
  (so `tl_host_sig_handler` runs), `SIGSEGV`/`SIGBUS` never blocked
  on interpreter threads. Guest `pthread_sigmask` requests never
  reach the host (§4.2) — they only move `tl_guest_blocked_mask`.
  This separation is the whole point: guest libuv blocks *all*
  signals around registration expecting host protection; under `tl`
  the registry mutation happens synchronously inside
  `host_call_dispatch` on the interpreter thread, so no guest signal
  can be lost in that window, and the guest block request is
  satisfied semantically by §4.5 honouring the recorded mask.
- Delivery eligibility, per guest thread:
  `pending & ~blocked & ~<mask applied while in a guest handler>`.
  A signal caught while blocked stays pending (bit remains set) and
  is delivered by the §4.5 check that follows the unblocking
  `pthread_sigmask` return — matching POSIX "blocked ⇒ pending".
- New guest threads inherit the creator's blocked mask and start
  with an empty pending set (POSIX `pthread_create` rule), set up in
  the `pthread_create` intercept (`tl.c:864`) next to the existing
  `ThreadCtx` allocation.

### 4.5 Safe-point delivery

Delivery runs **only** where the guest `Cpu` is consistent and
`tl` is in normal (non-handler, non-fault-armed) context:

1. Top of the `run_interp` loop, before the import check/fetch
   (`tl.c:994`) — the between-instructions point (agents/09 §7.5).
   Cheap form: test the `sig_atomic_t` snapshot first; only enter
   the slow path (locking, registry walk) when bits are set.
2. Immediately after `host_call_dispatch` returns, before `continue`
   — covers signals that interrupted a long host call (`kevent`
   `EINTR`, §4.3) and signals self-raised by the just-completed call
   (`kill(self)`, §4.2). After delivery, guest execution continues
   at the dispatch-set `pc=x30` unless the handler changed state.
3. On return from a guest `sigprocmask` unblock (§4.2) — wakes
   blocked-then-pending signals without waiting for more execution.

Guard: a `_Thread_local int tl_interp_depth`; `run_guest_fn2`
increments it (`tl.c:785`), and delivery only runs at depth 1 (the
outermost interpreter). A signal arriving while a guest handler
itself is running (nested `run_interp`) is delivered after the
outer handler returns — documented divergence, avoids unbounded
handler nesting on the shared handler stack. Never deliver while
`g_fault_armed` (`tl.c:52`).

Algorithm (`tl_deliver_pending`, normal context):

```c
for sig in 1..31 (target = this guest thread; process-wide signals
                  prefer the main guest thread, §6):
  if !(pending & ~blocked) continue for this thread;
  clear pending bit for sig (before invoking: one-shot & re-raise rules);
  a = g_guest_sa[sig];
  if a.handler == SIG_IGN:            drop; continue;      /* §4.3 */
  if a.handler == SIG_DFL:            tl_sig_default(sig); continue;
  if a.flags & SA_RESETHAND:          g_guest_sa[sig] = kDfl; /* host
                                     disposition stays tl's (§4.3);
                                     registry now says DFL         */
  if a.flags & SA_SIGINFO:            defer+log (needs fabricated
                                     siginfo/ucontext, §5-C); drop-or-queue
  else run_guest_handler(a.handler, sig);   /* x0=sig, x1=0 today;
                                     handler stack swap inside   */
```

`tl_sig_default(sig)` is a small table, not the kernel:

| Signal | Guest-`DFL` action under `tl` |
|---|---|
| `SIGINT SIGTERM SIGHUP SIGQUIT` | Recorded-`DFL` ⇒ `tl` teardown path of agents-app/29 §3.2: restore terminal + saved host dispositions, reset host to `SIG_DFL`, `raise(sig)` (fallback `_exit(128+sig)`). Truthful `WIFSIGNALED`; §4.6. |
| `SIGPIPE` | Only reachable if guest explicitly recorded `DFL` and a raise/kill generated it (plain `write` `EPIPE` never reaches here — host `IGN`, §4.3). Emulate default: terminate via §4.6 re-raise (`128+13`). Log loudly: this is the §2.3 window, and `tl` closing it by *not* dying is the more common correct outcome — see open question §7. |
| `SIGCHLD` | Drop (default ignore on Darwin). Node/libuv polls children itself. |
| `SIGWINCH SIGURG SIGIO` | Drop; `SIGWINCH` with a guest handler goes through the normal handler path above (that is how Node resize listeners get it). |
| `SIGTSTP SIGTTIN SIGTTOU` (+`SIGCONT`) | Job-control default: restore startup termios, host `DFL`, `raise` (stops `tl` for real); `SIGCONT` handler re-applies guest shadow termios — agents-app/29 §8.4. No guest handler normally tracked for these in Node; support = the re-raise dance only. |
| others Term/Core (`SIGABRT` via guest `raise` only, `SIGXCPU`…) | `_exit(128+sig)` after a diagnostic naming signum + recorded disposition history. Core-dump fidelity is out of scope. |

Two worked flows:

- **`SIGPIPE` (the common Node case).** Startup records+half-forwards
  `IGN`. Guest `write()` → host `IGN` → `EPIPE` returned to guest
  libuv → `UV_EPIPE` → JS error event. `tl` never sees a signal, no
  safe point needed. JS adds `process.on('SIGPIPE')` → guest libuv
  registers `uv__signal_handler` → `tl` records it, reinstalls
  `tl_host_sig_handler`; next `EPIPE` generates a real pending
  `SIGPIPE` → EINTR wakes host call → safe point → 
  `run_guest_handler(uv__signal_handler, 13)` → guest handler writes
  `{13, handle}` to *its* pipe → `uv_run` next iteration dispatches
  to `SignalWrap` → JS listener. One delivery, libuv queueing intact.
- **`SIGINT` (the common Ctrl-C case).** No JS listener: recorded
  `DFL` (Node startup) → pending bit → `tl_sig_default`: terminal
  restore, saved dispositions back, re-raise → shell sees signal
  death 130. With JS listener: same first hop as SIGPIPE above →
  library pipe → `process.emit('SIGINT')`; if the listener calls
  `process.exit`, guest `exit` intercept (`tl.c:854`) drains `atexit`
  and `_exit`s — the handler runs to completion first because
  delivery happened at a safe point, not inside the host call.

Honest limitation of the `run_guest_handler` vehicle: the handler
executes on `tl`'s separate handler stack with a fresh `Cpu` frame
(`x30=0`), **not** interrupting the interrupted guest stack. A
handler that `siglongjmp`s out (`sigsetjmp` in event-loop code), or
inspects its interrupted `ucontext`, or depends on stack addresses
/alloca depth, will misbehave. libuv's `uv__signal_handler` does
none of these (it writes to a pipe) — true for Node's realistic
signal surface. Option C (§5) is the fix when needed.

### 4.6 Signal-class rules (what may touch the host disposition)

| Class | Signals | Host disposition | Guest registry |
|---|---|---|---|
| Fault/sync | `SIGSEGV SIGBUS SIGILL SIGFPE SIGTRAP SIGSYS` | **Always `tl`'s** `fault_handler` (§1.2). Never overwritten by guest registration, never blocked (§4.4). | Recorded; delivery only if *raised* (`kill`/`raise`, §4.2) and no `SA_SIGINFO`. Fault-origin delivery deferred (Option C, §5) — MVP: current behaviour, guest 139 + pc report, even if a guest handler is recorded (log `deliveries_deferred`). V8 Wasm trap handler (`SA_SIGINFO` on `SIGSEGV`) is in this deferred bucket: Node without it loses Wasm bounds-trap recovery and may crash on OOB — accepted MVP risk, §7. |
| Managed async | `SIGINT SIGTERM SIGHUP SIGQUIT SIGPIPE SIGWINCH SIGUSR1 SIGUSR2 SIGALRM SIGCHLD SIGCONT SIGXFSZ(SIG_IGN at startup)` | `tl_host_sig_handler` (§4.3), except recorded-`IGN` ⇒ host `IGN` half-forward. | Full record + §4.5 delivery/default table. |
| Job control | `SIGTSTP SIGTTIN SIGTTOU` | `tl` handler for the restore+re-raise dance (table above). | Recorded; handler invocation if guest installs one (rare). |
| Uncatchable | `SIGKILL SIGSTOP` | Kernel. | `sigaction`/`signal`/mask ops touching them: `EINVAL`/silently excluded from masks, exactly as host would. |

---

## 5. Options considered

| | A. Forward to host (§3) | **B. Record + own handler + safe-point delivery (§4)** | C. Full guest-frame delivery | D. `sigwait` thread |
|---|---|---|---|---|
| Host handler = | guest VA | `tl_host_sig_handler` (§4.3) | `tl_host_sig_handler` | none (all blocked) |
| Guest handler runs | host kernel jumps to arm64 bytes → crash | `run_guest_handler` at loop top / post-host-call | at `pc=handler`, fake frame on guest stack, `sigreturn` sentinel restores | same as B, triggered by wait thread |
| Fidelity | broken | handler sees `x0=sig`, own stack; no `ucontext`, no longjmp-out, latency ≤ one host call, coalescing OK | exact async semantics; `SA_SIGINFO`+`ucontext` fabricable; handler interrupts real stack, `siglongjmp`-out works | same as B, plus no `EINTR` noise to guest syscalls |
| Cost/risk | zero code, crashes Node on first `SIGINT`/`SIGPIPE`-listener/`process.kill` | reuses `atexit`/`run_guest_fn2` machinery (`tl.c:785`); EINTR divergence (§4.3); self-pipe fd visible | must construct Darwin arm64 `sigframe`/`ucontext64` layout on guest stack + intercept `sigreturn` (kernel-entry syscall via `svc`, version-fragile) + restore mask/flags | every host thread (incl. threads host libs spawn behind forwarded calls) must block before creation; `pthread_kill`-direction lost (wait thread takes all); `fork` must re-block in child |
| Verdict | **Reject** (keep only `SIG_IGN` half-forward) | **MVP.** Covers 100% of Node/libuv's real surface (§2): libuv handler is plain `sa_handler`, pipe-writing only | Phase 2, gated on a concrete need (addon `SA_SIGINFO` handler, longjmp-from-handler, or V8 trap delivery) | Viable B-variant if `EINTR` noise proves harmful in tests; otherwise extra moving part (dedicated thread, fork re-arming) for no Node-visible gain |

Option C sketch (when justified): at a safe point, push a fabricated
Darwin arm64 signal frame (saved `x0–x30, sp, pc` + `siginfo` +
`ucontext64`) onto the *guest* stack (or recorded `sigaltstack`),
set `pc=handler, x0=sig, x1=&siginfo, x2=&ucontext, x30 =
TL_SIGRETURN_SENTINEL`; intercept the guest `sigreturn` syscall (and
a plain `ret` to the sentinel) to restore regs/mask and resume.
This is agents/09 §7.5 verbatim, narrowed to Darwin layouts. The
registry/pending/self-pipe machinery of B is reused unchanged —
C replaces only the invocation vehicle.

---

## 6. Threads, fork/exec, directed signals

- **Process-wide generation** (tty `SIGINT`, external `kill`, JS
  `process.kill(pid)`): deliver on the **main guest thread**
  (Node's `SignalWrap` loop lives there; libuv's handler writes to
  the correct per-loop pipe regardless of which guest thread invoked
  it, §4.5 — so thread choice is about whose mask is honoured, main
  is the least surprising). If main is blocked for that signum and
  another guest thread is not, deliver there instead (first
  unblocked thread with a recorded handler; main preferred).
- **`pthread_kill(thread, sig)` / `tgkill`:** target that guest
  thread's pending set only. Guest `pthread_kill` of a libuv signal
  handle's thread is how some embedder tests poke loops — same path.
- **Signals arriving while no guest thread is at a safe point**
  (all threads inside long host calls): bits stay pending; the
  first thread to reach §4.5 point 1/2 delivers (process-wide) —
  bounded by the longest uninterruptible host call, and §4.3's
  no-`SA_RESTART` makes most host calls interruptible. A guest
  thread parked in a forwarded `pthread_join`/`futex` wait is the
  known worst case (host `EINTR` may or may not surface through libuv's
  wrapper) — delivery latency there is logged under trace, accepted MVP.
- **`fork` (guest `fork`/`vfork` forwarded to host):** child inherits
  host dispositions (`tl` handlers — harmless, they only set bits)
  and a copy of the guest registry (correct: POSIX preserves
  dispositions across fork). `tl` must, in the child (fork agent's
  `atfork` hook): clear all pending bits (POSIX), close/recreate the
  self-pipe (the write end may be held by the parent's copy), keep
  recorded handlers. Guest libuv's `uv_loop_fork` recreates *its*
  pipe in guest code as usual and works on top of this unchanged.
- **`exec`/`posix_spawn` of a child Node:** kernel resets caught
  handlers to `DFL` in the new image and preserves `IGN` — matching
  native Node, whose libuv child-init additionally resets signals
  1–31 to `DFL` before `execve` (that reset runs as *guest* libuv
  code → recorded by §4.2, host half-forwards follow §4.3). `tl`'s
  self-pipe is `FD_CLOEXEC` so it never leaks into the child. If
  `tl` itself is the thing exec'd (new `tl run` image), §4.3
  reinstall happens at startup and the registry starts empty —
  correct, since exec clears caught dispositions.
- **Guest threads created by host library code** behind a forwarded
  call (e.g. a framework spawning a thread that calls back into
  guest code): out of model today (`guest_thread_entry` is the only
  creator, §0); if that changes, new host threads must inherit
  `tl`'s fixed mask (§4.4) via a `pthread_create` wrapper audit.

---

## 7. Diagnostics, tests, risks

Diagnostics: `TL_TRACE_SIGNALS=1` logs, at registration and delivery:
`signum, handler(guest VA|DFL|IGN), flags, mask, thread, action
(deliver|drop-IGN|default|deferred-SIGINFO|deferred-fault)`. Counters
for `deliveries`, `coalesced_drops`, `deferred_siginfo`,
`deferred_fault` (mirroring agents/09's `deliveries_deferred`).

Acceptance (guest C tests compiled arm64, then Node one-liners):

- [ ] `signal(SIGPIPE,SIG_IGN)` + write to reader-closed pipe →
      `EPIPE`, process alive, exit 0 (not 141).
- [ ] Guest `signal(SIGINT,h)`; `raise(SIGINT)` → `h` runs at safe
      point, prints, guest resumes and exits 0. Exit code is **not**
      139/132 (the §3 crash signature).
- [ ] Guest handler + external `kill -INT <tlpid>` while blocked in
      libuv `uv_run` idle loop → JS (`process.on('SIGINT')`) listener
      fires within one loop turn of the `EINTR`; handler calling
      `process.exit(3)` → exit 3.
- [ ] No listener: `kill -INT` → shell reports signal death
      (`WIFSIGNALED`, `128+2` equivalent), terminal restored
      (agents-app/29 §8) — not exit 0, not a `tl` diagnostic crash.
- [ ] `sigprocmask` block `SIGINT`, `raise`, handler does **not** run;
      unblock → runs exactly once. `sigaction(old)` round-trip returns
      the recorded handler VA/mask/flags.
- [ ] `SA_RESETHAND` one-shot: first raise → handler; second →
      default action. `SA_SIGINFO` registration → recorded, logged
      `deferred_siginfo`, no host crash.
- [ ] Node: `node -e 'process.on("SIGTERM",…)'` + `kill -TERM` →
      listener runs. `node big-output.js | head -1` → no 141 death.
      `node -e 'process.kill(process.pid,"SIGINT")'` with listener →
      listener runs (inherited-pending path, §4.2).
- [ ] Regression: guest null-deref still exits 139 with guest PC
      (`fault_handler` intact) **even after** the guest registers a
      `SIGSEGV` handler; guest `sigaction(SIGKILL,…)` → `EINVAL`.

Risks / open questions:

1. **`EINTR` vs `SA_RESTART` fidelity (§4.3).** Guest code that
   assumes restart (raw `read` loops outside libuv) may see spurious
   `EINTR` where native Node would not. Mitigation if tests bite:
   retry-once wrapper in `host_call_dispatch` for the known
   restartable calls when delivery just happened. Measure first.
2. **V8 Wasm trap handler** needs fault-origin `SA_SIGINFO`
   delivery (Option C). Until then, Wasm OOB traps crash where
   native Node recovers. Node scripts not using Wasm are unaffected;
   this is the strongest known pull toward Option C.
3. **`SIGPIPE`-DFL default (§4.5):** guest explicitly recording
   `DFL` for `SIGPIPE` then generating it — emulate death (faithful)
   or drop (Node-spirited)? Spec says faithful; flagged because
   libuv's unregister-to-`DFL` makes "explicit" fuzzy. Decide with a
   test against native Node behaviour before coding the table row.
4. **Handler-stack divergence (§4.5):** handlers observing stack
   addresses, `alloca` depth, or `siglongjmp`-ing out will misbehave
   under B. Acceptable for libuv's handler; addons doing otherwise
   are the Option-C trigger.
5. **Directed-signal origin info** (`si_pid`) is dropped by the
   bitmask pending model (§4.1). Only matters to `SA_SIGINFO`
   handlers — already deferred with them.
6. **Self-pipe fd visibility (§4.3):** guest code enumerating fds
   (`/dev/fd`, `closefrom`) can see/clobber `tl`'s pipe. Same class
   of accepted divergence as `tl`'s other internal fds; revisit only
   if a Node test trips on it.

---

## 8. Inventory: surface → status after MVP

| Surface | Today (§1) | After §4 MVP |
|---|---|---|
| `signal()` | blind-forward (crash if fn≠DFL/IGN) | recorded; `IGN` half-forwarded |
| `sigaction()` plain | blind-forward (§3 crash) | recorded + §4.5 delivery |
| `sigaction()` `SA_SIGINFO` / sync signals | blind-forward, clobbers `fault_handler` | recorded, host untouched, deferred (Option C) |
| `sigprocmask`/`pthread_sigmask` | blind-forward (blocks `tl` faults) | per-guest-thread recorded mask |
| `kill`/`raise`/`pthread_kill` (self/thread) | host delivery | pending bit → safe-point delivery |
| `kill` (other pid) | forwarded ✓ | forwarded ✓ (unchanged) |
| `sigaltstack` | blind-forward | recorded no-op |
| default actions `SIGINT/TERM/…` | OS default on `tl` (no restore) | emulated: restore + re-raise (29 §3.2) |
| `SIGPIPE` `EPIPE` semantics | correct only by accident (startup `IGN` forwarded) | correct by construction (§4.3/§4.5) |

Implementation is contained: registry + pending + self-pipe +
`tl_host_handler` + intercepts in `host_call_dispatch` + two extra
checks in `run_interp`/`host_call_dispatch` return path. No loader,
decoder, or ABI changes. Option C, when needed, slots in by replacing
only the invocation inside `tl_deliver_pending`.



